//! The summary itself: per channel, the minimum, maximum and RMS of every bucket of samples,
//! at a base resolution and coarser levels, and the per-pixel query the timeline draws from.
//!
//! Values are stored quantized, exactly as they are written to disk, so a summary read from
//! the cache is identical to the one that was built:
//!
//! - minimum and maximum as `i16`, `round(x · 32767)` with `x` clamped to −1…1. Rounding is
//!   monotonic, so the stored peak of a bucket is exactly the quantized peak of its samples.
//! - RMS as `u16`, `round(rms · 65535)`.
//!
//! A base bucket holds [`BASE_BUCKET_48K`] samples at 48 kHz (about 5.3 ms), scaled with the
//! sample rate so every stream has the same time resolution. Each coarser level combines
//! [`LEVEL_FACTOR`] buckets of the level below, up to a single bucket for the whole stream.
//! Coarser levels are derived from the base level, never stored.

use std::fmt;
use std::ops::Range;

use fc_core::{Rational, Time};
use fc_media::{AudioBlock, AudioFormat};

use crate::WaveformError;

/// Samples per base bucket at 48 kHz. Other rates scale it to the same duration.
pub const BASE_BUCKET_48K: u32 = 256;
/// Buckets of one level combined into one bucket of the next coarser level.
pub const LEVEL_FACTOR: usize = 4;

const PEAK_STEPS: f32 = 32767.0;
const RMS_STEPS: f64 = 65535.0;

/// Samples per base bucket for `sample_rate`: [`BASE_BUCKET_48K`] scaled to about 5.3 ms.
pub fn base_bucket(sample_rate: u32) -> u32 {
    let n = (u64::from(BASE_BUCKET_48K) * u64::from(sample_rate) + 24_000) / 48_000;
    n.clamp(1, u64::from(u32::MAX)) as u32
}

/// A sample value as stored: `round(x · 32767)`, clamped to full scale. Not-a-number is 0.
pub fn quantize_peak(x: f32) -> i16 {
    if x.is_nan() {
        return 0;
    }
    (x.clamp(-1.0, 1.0) * PEAK_STEPS).round() as i16
}

/// An RMS value as stored: `round(rms · 65535)`, clamped to 0…1.
pub fn quantize_rms(x: f64) -> u16 {
    if x.is_nan() {
        return 0;
    }
    (x.clamp(0.0, 1.0) * RMS_STEPS).round() as u16
}

/// The sample value a stored peak stands for.
pub fn peak_value(q: i16) -> f32 {
    f32::from(q) / PEAK_STEPS
}

/// The RMS a stored value stands for.
pub fn rms_value(q: u16) -> f32 {
    (f64::from(q) / RMS_STEPS) as f32
}

/// One bucket of one channel, quantized (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Bucket {
    pub min: i16,
    pub max: i16,
    pub rms: u16,
}

/// What one pixel column shows: the lowest and highest sample and the RMS of the samples
/// under it, in full-scale units (−1…1).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Peak {
    pub min: f32,
    pub max: f32,
    pub rms: f32,
}

impl Peak {
    /// The larger of `|min|` and `|max|`.
    pub fn abs_max(&self) -> f32 {
        self.min.abs().max(self.max.abs())
    }
}

/// Which channels a query combines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Channels {
    /// Every channel: lowest minimum, highest maximum, RMS over all samples.
    #[default]
    All,
    /// One channel by index. An index past the last channel has no data.
    One(u16),
}

/// Combines buckets, weighting RMS by the samples each bucket covers.
#[derive(Debug, Clone, Copy)]
struct Acc {
    min: i16,
    max: i16,
    sum_sq: f64,
    n: u64,
}

impl Acc {
    const EMPTY: Acc = Acc {
        min: i16::MAX,
        max: i16::MIN,
        sum_sq: 0.0,
        n: 0,
    };

    fn add(&mut self, b: Bucket, n: u64) {
        self.min = self.min.min(b.min);
        self.max = self.max.max(b.max);
        let r = f64::from(b.rms) / RMS_STEPS;
        self.sum_sq += r * r * n as f64;
        self.n += n;
    }

    fn rms(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            (self.sum_sq / self.n as f64).sqrt()
        }
    }

    fn bucket(&self) -> Bucket {
        Bucket {
            min: self.min,
            max: self.max,
            rms: quantize_rms(self.rms()),
        }
    }

    fn peak(&self) -> Option<Peak> {
        (self.n > 0).then(|| Peak {
            min: peak_value(self.min),
            max: peak_value(self.max),
            rms: self.rms() as f32,
        })
    }
}

/// One resolution: `len` buckets of `span` samples per channel, channel after channel. The
/// last bucket covers what is left of the stream.
#[derive(Clone, PartialEq, Eq)]
struct Level {
    span: u64,
    len: usize,
    data: Vec<Bucket>,
}

impl Level {
    fn channel(&self, c: usize) -> &[Bucket] {
        &self.data[c * self.len..(c + 1) * self.len]
    }

    /// Samples covered by bucket `i`.
    fn count(&self, i: usize, frames: u64) -> u64 {
        if i + 1 == self.len {
            frames - i as u64 * self.span
        } else {
            self.span
        }
    }

    fn coarsen(&self, frames: u64, channels: usize) -> Level {
        let len = self.len.div_ceil(LEVEL_FACTOR);
        let mut data = Vec::with_capacity(len * channels);
        for c in 0..channels {
            for (j, group) in self.channel(c).chunks(LEVEL_FACTOR).enumerate() {
                let mut acc = Acc::EMPTY;
                for (k, &b) in group.iter().enumerate() {
                    acc.add(b, self.count(j * LEVEL_FACTOR + k, frames));
                }
                data.push(acc.bucket());
            }
        }
        Level {
            span: self.span * LEVEL_FACTOR as u64,
            len,
            data,
        }
    }
}

/// The waveform summary of one audio stream. Immutable; share it with `Arc`.
///
/// Times are source presentation times: the first sample is at [`Waveform::start`] (the
/// stream's first timestamp, such as 800/48000 s after the video for AAC in some iPhone
/// clips), and sample `k` at `start + k / sample_rate`.
#[derive(Clone, PartialEq, Eq)]
pub struct Waveform {
    format: AudioFormat,
    start: Time,
    frames: u64,
    /// `frames / sample_rate` and `start` plus that, checked when the summary is made so the
    /// accessors can't overflow whatever start a provider or a cache file reports.
    duration: Time,
    end: Time,
    /// Base level first; the last level has at most one bucket.
    levels: Vec<Level>,
}

impl fmt::Debug for Waveform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waveform")
            .field("format", &self.format)
            .field("start", &self.start)
            .field("frames", &self.frames)
            .field("bucket_samples", &self.bucket_samples())
            .field("levels", &self.levels.len())
            .finish_non_exhaustive()
    }
}

impl Waveform {
    /// Builds the coarser levels over `base` (channel after channel, `ceil(frames / span)`
    /// buckets each). `None` if the sizes don't agree or the end time doesn't fit in a
    /// [`Time`].
    pub(crate) fn from_base(
        format: AudioFormat,
        start: Time,
        frames: u64,
        span: u32,
        base: Vec<Bucket>,
    ) -> Option<Waveform> {
        let channels = usize::from(format.channels);
        if format.sample_rate == 0 || channels == 0 || span == 0 {
            return None;
        }
        let duration = Time::from_seconds(
            Rational::try_new(i64::try_from(frames).ok()?, i64::from(format.sample_rate)).ok()?,
        );
        let end = start.checked_add(duration).ok()?;
        let span = u64::from(span);
        let len = usize::try_from(frames.div_ceil(span)).ok()?;
        if base.len() != len.checked_mul(channels)? {
            return None;
        }
        let mut levels = vec![Level {
            span,
            len,
            data: base,
        }];
        loop {
            let top = levels.last().expect("at least the base level");
            if top.len <= 1 {
                break;
            }
            let next = top.coarsen(frames, channels);
            levels.push(next);
        }
        Some(Waveform {
            format,
            start,
            frames,
            duration,
            end,
            levels,
        })
    }

    /// The base level, channel after channel, as written to disk.
    pub(crate) fn base_data(&self) -> &[Bucket] {
        &self.levels[0].data
    }

    /// The decoded format: the stream's own rate and channel count.
    pub fn format(&self) -> AudioFormat {
        self.format
    }

    pub fn sample_rate(&self) -> u32 {
        self.format.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.format.channels
    }

    /// Presentation time of the first sample.
    pub fn start(&self) -> Time {
        self.start
    }

    /// Samples per channel.
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Exactly `frames / sample_rate`.
    pub fn duration(&self) -> Time {
        self.duration
    }

    /// Presentation time just after the last sample.
    pub fn end(&self) -> Time {
        self.end
    }

    /// Samples per base bucket: the finest detail a query can show.
    pub fn bucket_samples(&self) -> u32 {
        self.levels[0].span as u32
    }

    /// Duration of one base bucket. When a pixel is shorter than this, neighboring pixels
    /// show the same bucket.
    pub fn bucket_duration(&self) -> Time {
        Time::from_seconds(Rational::new(
            i64::from(self.bucket_samples()),
            i64::from(self.format.sample_rate),
        ))
    }

    /// Number of levels, base level included.
    pub fn level_count(&self) -> usize {
        self.levels.len()
    }

    /// Samples per bucket at `level`.
    pub fn level_span(&self, level: usize) -> Option<u64> {
        self.levels.get(level).map(|l| l.span)
    }

    /// The buckets of one channel at one level; empty if either is out of range.
    pub fn buckets(&self, level: usize, channel: u16) -> &[Bucket] {
        match self.levels.get(level) {
            Some(l) if channel < self.format.channels => l.channel(usize::from(channel)),
            _ => &[],
        }
    }

    /// Bytes held in memory by all levels.
    pub fn memory_bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|l| l.data.len() * std::mem::size_of::<Bucket>())
            .sum()
    }

    /// Min, max and RMS for each of `width` equal columns of `range` (source presentation
    /// time). Column `i` covers `range.start + (range.end − range.start) · [i, i+1) / width`
    /// and combines every base bucket holding a sample under it, so the result is exact to
    /// the base bucket however far the view is zoomed out. Columns with no audio under them
    /// (before the start, after the end, or an empty range) are `None`.
    pub fn peaks(&self, range: Range<Time>, width: u32, channels: Channels) -> Vec<Option<Peak>> {
        let mut out = Vec::new();
        self.peaks_into(range, width, channels, &mut out);
        out
    }

    /// [`Waveform::peaks`] into a reused buffer.
    pub fn peaks_into(
        &self,
        range: Range<Time>,
        width: u32,
        channels: Channels,
        out: &mut Vec<Option<Peak>>,
    ) {
        out.clear();
        out.resize(width as usize, None);
        if width == 0 || range.end <= range.start || self.frames == 0 {
            return;
        }
        let selected = match channels {
            Channels::All => 0..usize::from(self.format.channels),
            Channels::One(c) if c < self.format.channels => usize::from(c)..usize::from(c) + 1,
            Channels::One(_) => return,
        };
        let map = PixelMap::new(self.start, self.format.sample_rate, &range, width);
        let frames = i128::from(self.frames);
        let span = i128::from(self.levels[0].span);
        let mut first = map.bounds(0).0;
        for (i, slot) in out.iter_mut().enumerate() {
            let (next_floor, next_ceil) = map.bounds(i as u32 + 1);
            // Samples overlapping the column: [floor(left edge), ceil(right edge)).
            let (a, b) = (first.max(0), next_ceil.min(frames));
            first = next_floor;
            if a >= b {
                continue;
            }
            let lo = (a / span) as usize;
            let hi = ((b + span - 1) / span) as usize;
            let mut acc = Acc::EMPTY;
            for c in selected.clone() {
                self.aggregate(c, lo, hi, &mut acc);
            }
            *slot = acc.peak();
        }
    }

    /// The combined peak of everything in `range`, or `None` if it holds no audio.
    pub fn peak(&self, range: Range<Time>, channels: Channels) -> Option<Peak> {
        self.peaks(range, 1, channels)[0]
    }

    /// Adds base buckets `lo..hi` of one channel to `acc`, taking whole coarser buckets where
    /// they fit, so a column costs at most a few buckets per level.
    fn aggregate(&self, channel: usize, mut lo: usize, mut hi: usize, acc: &mut Acc) {
        let top = self.levels.len() - 1;
        for (l, level) in self.levels.iter().enumerate() {
            if lo >= hi {
                return;
            }
            let data = level.channel(channel);
            if l == top {
                for (i, &b) in data.iter().enumerate().take(hi).skip(lo) {
                    acc.add(b, level.count(i, self.frames));
                }
                return;
            }
            while lo < hi && !lo.is_multiple_of(LEVEL_FACTOR) {
                acc.add(data[lo], level.count(lo, self.frames));
                lo += 1;
            }
            // The end of the stream is a boundary at every level: the last coarser bucket
            // covers exactly what is left.
            if hi != level.len {
                while hi > lo && !hi.is_multiple_of(LEVEL_FACTOR) {
                    hi -= 1;
                    acc.add(data[hi], level.count(hi, self.frames));
                }
            }
            // Both edges met inside this level: nothing is left for the coarser ones.
            if lo >= hi {
                return;
            }
            lo /= LEVEL_FACTOR;
            hi = hi.div_ceil(LEVEL_FACTOR);
        }
    }
}

/// Column edges as sample positions: edge `i` of `w` lies `a + d · i / w` samples after the
/// first sample. Exact in 128-bit integers; floating point only for values too large for
/// that, which real media never reaches.
enum PixelMap {
    Exact {
        an: i128,
        ad: i128,
        dn: i128,
        dd: i128,
        w: i128,
    },
    Float {
        a: f64,
        d: f64,
        w: f64,
    },
}

impl PixelMap {
    fn new(start: Time, rate: u32, range: &Range<Time>, width: u32) -> PixelMap {
        let r = Rational::from_int(i64::from(rate));
        let exact = || -> Option<PixelMap> {
            let a = range
                .start
                .seconds()
                .checked_sub(start.seconds())
                .ok()?
                .checked_mul(r)
                .ok()?;
            let d = range
                .end
                .seconds()
                .checked_sub(range.start.seconds())
                .ok()?
                .checked_mul(r)
                .ok()?;
            let (an, ad) = (i128::from(a.num()), i128::from(a.den()));
            let (dn, dd) = (i128::from(d.num()), i128::from(d.den()));
            let w = i128::from(width);
            // The largest numerator is |an·dd·w| + |dn·ad·w|, at the last edge.
            let left = an.checked_mul(dd)?.checked_mul(w)?.checked_abs()?;
            let right = dn.checked_mul(ad)?.checked_mul(w)?.checked_abs()?;
            left.checked_add(right)?;
            ad.checked_mul(dd)?.checked_mul(w)?;
            Some(PixelMap::Exact { an, ad, dn, dd, w })
        };
        exact().unwrap_or_else(|| {
            let rate = f64::from(rate);
            PixelMap::Float {
                a: (range.start.as_secs_f64() - start.as_secs_f64()) * rate,
                d: (range.end.as_secs_f64() - range.start.as_secs_f64()) * rate,
                w: f64::from(width),
            }
        })
    }

    /// Floor and ceiling of edge `i`.
    fn bounds(&self, i: u32) -> (i128, i128) {
        match *self {
            PixelMap::Exact { an, ad, dn, dd, w } => {
                let num = an * dd * w + dn * ad * i128::from(i);
                let den = ad * dd * w;
                (num.div_euclid(den), -(-num).div_euclid(den))
            }
            PixelMap::Float { a, d, w } => {
                let p = a + d * f64::from(i) / w;
                // `as` saturates, which clamps far-away edges to the ends of the stream.
                (p.floor() as i128, p.ceil() as i128)
            }
        }
    }
}

/// Running min, max and sum of squares of the current bucket of one channel.
#[derive(Debug, Clone, Copy)]
struct SampleAcc {
    min: f32,
    max: f32,
    sum_sq: f64,
}

impl SampleAcc {
    const EMPTY: SampleAcc = SampleAcc {
        min: f32::INFINITY,
        max: f32::NEG_INFINITY,
        sum_sq: 0.0,
    };

    fn take(&mut self, samples: impl Iterator<Item = f32>) {
        let (mut lo, mut hi, mut sq) = (self.min, self.max, 0.0f64);
        for s in samples {
            let s = if s.is_finite() { s } else { 0.0 };
            lo = lo.min(s);
            hi = hi.max(s);
            sq += f64::from(s) * f64::from(s);
        }
        self.min = lo;
        self.max = hi;
        self.sum_sq += sq;
    }
}

/// Timestamp differences up to this many samples are rounding, not gaps or overlaps.
const JITTER: u64 = 2;

/// Builds a [`Waveform`] from decoded blocks in presentation order.
///
/// Blocks are placed by their timestamps: the first block's start is the waveform's start,
/// a gap of up to one second is filled with silence and an overlap of up to one second is
/// trimmed, when the block still starts after the one before it. Anything else (a jump of
/// more than a second, a block that starts at or before the previous one's start, as when
/// a provider has no timestamps, or a time that doesn't fit) is a discontinuity: the audio
/// is kept contiguous so nothing is lost, and later blocks are placed relative to where it
/// continued.
pub struct WaveformBuilder {
    format: AudioFormat,
    span: u32,
    start: Option<Time>,
    written: u64,
    /// Samples added to every block's position since the last discontinuity.
    shift: i64,
    /// Where the previous block was meant to start, in samples after the first.
    last_at: Option<i64>,
    fill: u32,
    acc: Vec<SampleAcc>,
    base: Vec<Vec<Bucket>>,
}

impl fmt::Debug for WaveformBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaveformBuilder")
            .field("format", &self.format)
            .field("span", &self.span)
            .field("start", &self.start)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl WaveformBuilder {
    /// A builder for blocks in `format`, with `samples_per_bucket` samples per base bucket
    /// (normally [`base_bucket`] of the rate).
    pub fn new(
        format: AudioFormat,
        samples_per_bucket: u32,
    ) -> Result<WaveformBuilder, WaveformError> {
        if format.sample_rate == 0 || format.channels == 0 || samples_per_bucket == 0 {
            return Err(WaveformError::Format(format!(
                "{format:?} with {samples_per_bucket} samples per bucket"
            )));
        }
        let channels = usize::from(format.channels);
        Ok(WaveformBuilder {
            format,
            span: samples_per_bucket,
            start: None,
            written: 0,
            shift: 0,
            last_at: None,
            fill: 0,
            acc: vec![SampleAcc::EMPTY; channels],
            base: vec![Vec::new(); channels],
        })
    }

    pub fn format(&self) -> AudioFormat {
        self.format
    }

    /// Duration of the audio taken so far.
    pub fn summarized(&self) -> Time {
        Time::from_seconds(Rational::new(
            self.written as i64,
            i64::from(self.format.sample_rate),
        ))
    }

    /// Adds the next block.
    pub fn push(&mut self, block: &AudioBlock) -> Result<(), WaveformError> {
        if block.format != self.format {
            return Err(WaveformError::Format(format!(
                "block in {:?}, expected {:?}",
                block.format, self.format
            )));
        }
        let ch = usize::from(self.format.channels);
        let frames = block.samples.len() / ch;
        if frames == 0 {
            return Ok(());
        }
        let start = *self.start.get_or_insert(block.start);
        let rate = i64::from(self.format.sample_rate);
        let written = i64::try_from(self.written).unwrap_or(i64::MAX);
        // Where the block's first sample belongs, in samples after the waveform's first.
        let at = block
            .start
            .seconds()
            .checked_sub(start.seconds())
            .and_then(|d| d.checked_mul(Rational::from_int(rate)))
            .ok()
            .map(Rational::round)
            .and_then(|at| at.checked_add(self.shift));
        let diff = at.and_then(|at| at.checked_sub(written));
        let mut skip = 0usize;
        let placed = match (at, diff) {
            (Some(at), Some(diff)) if diff.unsigned_abs() <= JITTER => at,
            (Some(at), Some(diff)) if diff > 0 && diff <= rate => {
                self.push_silence(diff.unsigned_abs());
                at
            }
            (Some(at), Some(diff))
                if diff < 0 && -diff <= rate && self.last_at.is_some_and(|last| at > last) =>
            {
                skip = usize::try_from(diff.unsigned_abs()).unwrap_or(usize::MAX);
                at
            }
            _ => {
                // A discontinuity: continue right here, and place later blocks from here.
                if let Some(shift) = diff.and_then(|d| self.shift.checked_sub(d)) {
                    self.shift = shift;
                }
                written
            }
        };
        self.last_at = Some(placed);
        if skip < frames {
            self.push_samples(&block.samples[skip * ch..frames * ch]);
        }
        Ok(())
    }

    fn push_samples(&mut self, mut samples: &[f32]) {
        let ch = self.acc.len();
        while !samples.is_empty() {
            let room = (self.span - self.fill) as usize;
            let take = room.min(samples.len() / ch);
            let (run, rest) = samples.split_at(take * ch);
            match ch {
                1 => self.acc[0].take(run.iter().copied()),
                2 => {
                    let (l, r) = self.acc.split_at_mut(1);
                    // One pass over interleaved stereo, the common case.
                    let (mut a, mut b) = (l[0], r[0]);
                    let (mut sa, mut sb) = (0.0f64, 0.0f64);
                    for &[x, y] in run.as_chunks::<2>().0 {
                        let x = if x.is_finite() { x } else { 0.0 };
                        let y = if y.is_finite() { y } else { 0.0 };
                        a.min = a.min.min(x);
                        a.max = a.max.max(x);
                        b.min = b.min.min(y);
                        b.max = b.max.max(y);
                        sa += f64::from(x) * f64::from(x);
                        sb += f64::from(y) * f64::from(y);
                    }
                    a.sum_sq += sa;
                    b.sum_sq += sb;
                    l[0] = a;
                    r[0] = b;
                }
                _ => {
                    for (c, acc) in self.acc.iter_mut().enumerate() {
                        acc.take(run[c..].iter().step_by(ch).copied());
                    }
                }
            }
            self.fill += take as u32;
            self.written += take as u64;
            if self.fill == self.span {
                self.flush();
            }
            samples = rest;
        }
    }

    fn push_silence(&mut self, mut n: u64) {
        while n > 0 {
            let take = u64::from(self.span - self.fill).min(n);
            for acc in &mut self.acc {
                acc.min = acc.min.min(0.0);
                acc.max = acc.max.max(0.0);
            }
            self.fill += take as u32;
            self.written += take;
            n -= take;
            if self.fill == self.span {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        let n = f64::from(self.fill);
        for (acc, out) in self.acc.iter_mut().zip(&mut self.base) {
            out.push(Bucket {
                min: quantize_peak(acc.min),
                max: quantize_peak(acc.max),
                rms: quantize_rms((acc.sum_sq / n).sqrt()),
            });
            *acc = SampleAcc::EMPTY;
        }
        self.fill = 0;
    }

    /// The finished summary. Fails only when the stream's end time doesn't fit in a
    /// [`Time`] (a corrupt first timestamp).
    pub fn finish(mut self) -> Result<Waveform, WaveformError> {
        if self.fill > 0 {
            self.flush();
        }
        let start = self.start.unwrap_or(Time::ZERO);
        let base: Vec<Bucket> = self.base.into_iter().flatten().collect();
        Waveform::from_base(self.format, start, self.written, self.span, base).ok_or_else(|| {
            WaveformError::Format(format!(
                "{} samples at {} Hz from {start:?} end past the longest time",
                self.written, self.format.sample_rate
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const STEREO: AudioFormat = AudioFormat::STEREO_48K;

    fn t(samples: i64) -> Time {
        Time::from_seconds(Rational::new(samples, 48_000))
    }

    /// A deterministic test signal: noise whose loudness changes every 1000 samples.
    fn signal(n: u64, c: usize) -> f32 {
        let mut x = n
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407 + c as u64 * 7919);
        x ^= x >> 33;
        let unit = (x % 20001) as f32 / 10000.0 - 1.0;
        let gain = ((n / 1000) % 7) as f32 / 6.0;
        unit * gain * if c == 0 { 1.0 } else { 0.5 }
    }

    fn block(start: Time, from: u64, frames: u64, ch: usize) -> AudioBlock {
        let samples: Vec<f32> = (from..from + frames)
            .flat_map(|n| (0..ch).map(move |c| signal(n, c)))
            .collect();
        AudioBlock {
            stream: 0,
            start,
            format: AudioFormat {
                sample_rate: 48_000,
                channels: ch as u16,
            },
            samples: Arc::from(samples),
        }
    }

    /// Builds from irregular blocks of `signal`.
    fn build(frames: u64, ch: usize, start: Time) -> Waveform {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: ch as u16,
        };
        let mut b = WaveformBuilder::new(format, 256).unwrap();
        let mut n = 0;
        let mut size = 1;
        while n < frames {
            let len = size.min(frames - n);
            b.push(&block(start + t(n as i64), n, len, ch)).unwrap();
            n += len;
            size = (size * 7 + 13) % 1500 + 1;
        }
        b.finish().unwrap()
    }

    /// Exact quantized min/max and RMS of samples `a..b` of one channel.
    fn brute(a: u64, b: u64, c: usize) -> (i16, i16, f64) {
        let (mut lo, mut hi, mut sq) = (f32::INFINITY, f32::NEG_INFINITY, 0.0f64);
        for n in a..b {
            let s = signal(n, c);
            lo = lo.min(s);
            hi = hi.max(s);
            sq += f64::from(s) * f64::from(s);
        }
        (
            quantize_peak(lo),
            quantize_peak(hi),
            (sq / (b - a) as f64).sqrt(),
        )
    }

    #[test]
    fn quantization_is_monotonic_and_clamped() {
        assert_eq!(quantize_peak(1.0), 32767);
        assert_eq!(quantize_peak(-1.0), -32767);
        assert_eq!(quantize_peak(3.0), 32767);
        assert_eq!(quantize_peak(f32::NEG_INFINITY), -32767);
        assert_eq!(quantize_peak(f32::NAN), 0);
        assert_eq!(quantize_rms(2.0), 65535);
        let mut prev = i16::MIN;
        for i in -2000..=2000 {
            let q = quantize_peak(i as f32 / 1999.0);
            assert!(q >= prev);
            prev = q;
        }
        assert!((peak_value(quantize_peak(0.3)) - 0.3).abs() <= 0.5 / 32767.0);
        assert_eq!(base_bucket(48_000), 256);
        assert_eq!(base_bucket(96_000), 512);
        assert_eq!(base_bucket(44_100), 235);
        assert_eq!(base_bucket(8_000), 43);
    }

    #[test]
    fn base_buckets_match_brute_force_for_any_block_sizes() {
        for ch in [1usize, 2, 3] {
            let frames = 10_000 * 2 + 37;
            let w = build(frames, ch, Time::ZERO);
            assert_eq!(w.frames(), frames);
            assert_eq!(w.bucket_samples(), 256);
            for c in 0..ch {
                let buckets = w.buckets(0, c as u16);
                assert_eq!(buckets.len(), frames.div_ceil(256) as usize);
                for (i, b) in buckets.iter().enumerate() {
                    let a = i as u64 * 256;
                    let (lo, hi, rms) = brute(a, (a + 256).min(frames), c);
                    assert_eq!((b.min, b.max), (lo, hi), "ch {c} bucket {i}");
                    assert!(
                        (f64::from(b.rms) - rms * 65535.0).abs() <= 0.5 + 1e-6,
                        "ch {c} bucket {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn levels_cover_the_stream_down_to_one_bucket() {
        let frames = 48_000 * 3 + 5;
        let w = build(frames, 2, Time::ZERO);
        let spans: Vec<u64> = (0..w.level_count())
            .map(|l| w.level_span(l).unwrap())
            .collect();
        assert_eq!(spans[0], 256);
        for pair in spans.windows(2) {
            assert_eq!(pair[1], pair[0] * 4);
        }
        assert_eq!(w.buckets(w.level_count() - 1, 0).len(), 1);
        for l in 1..w.level_count() {
            let span = w.level_span(l).unwrap();
            for (i, b) in w.buckets(l, 1).iter().enumerate() {
                let a = i as u64 * span;
                let (lo, hi, rms) = brute(a, (a + span).min(frames), 1);
                assert_eq!((b.min, b.max), (lo, hi), "level {l} bucket {i}");
                assert!((f64::from(rms_value(b.rms)) - rms).abs() < 1e-4);
            }
        }
        assert!(w.buckets(99, 0).is_empty() && w.buckets(0, 2).is_empty());
    }

    #[test]
    fn aligned_columns_are_exactly_the_buckets() {
        let start = t(800);
        let w = build(256 * 40, 2, start);
        let cols = w.peaks(start..w.end(), 40, Channels::One(0));
        for (i, col) in cols.iter().enumerate() {
            let b = w.buckets(0, 0)[i];
            let p = col.unwrap();
            assert_eq!((p.min, p.max), (peak_value(b.min), peak_value(b.max)));
            assert!((p.rms - rms_value(b.rms)).abs() < 1e-6);
        }
        // Half-bucket columns: two columns per bucket, each showing its bucket.
        let cols = w.peaks(start..w.end(), 80, Channels::One(1));
        for (i, col) in cols.iter().enumerate() {
            let b = w.buckets(0, 1)[i / 2];
            assert_eq!(col.unwrap().max, peak_value(b.max), "column {i}");
        }
    }

    /// Every column equals the brute-force combination of the base buckets under it, for
    /// many ranges and widths, so the walk through coarser levels never adds or drops one.
    #[test]
    fn columns_match_brute_force_at_every_zoom() {
        let start = t(800);
        let frames = 256 * 1000 + 100;
        let w = build(frames, 2, start);
        let base: Vec<&[Bucket]> = (0..2).map(|c| w.buckets(0, c)).collect();
        let nb = base[0].len() as i64;
        let mut seed = 12345u64;
        let mut rand = |m: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) % m
        };
        for _ in 0..300 {
            // Integer-sample ranges, partly outside the stream.
            let s0 = rand(frames + 2000) as i64 - 1000;
            let len = 1 + rand(frames) as i64;
            let width = 1 + rand(700) as i64;
            let chans = if rand(2) == 0 {
                Channels::All
            } else {
                Channels::One(1)
            };
            let cols = w.peaks(start + t(s0)..start + t(s0 + len), width as u32, chans);
            for (i, col) in cols.iter().enumerate() {
                let i = i as i64;
                let a = (s0 * width + len * i).div_euclid(width).max(0);
                let b = (-(-(s0 * width + len * (i + 1))).div_euclid(width)).min(frames as i64);
                if a >= b {
                    assert_eq!(*col, None);
                    continue;
                }
                let (lo, hi) = (a / 256, ((b + 255) / 256).min(nb));
                let (mut mn, mut mx, mut sq, mut n) = (i16::MAX, i16::MIN, 0.0f64, 0u64);
                let cs: Vec<usize> = match chans {
                    Channels::All => vec![0, 1],
                    Channels::One(c) => vec![c as usize],
                };
                for c in cs {
                    for k in lo..hi {
                        let bk = base[c][k as usize];
                        let cnt = (((k + 1) * 256).min(frames as i64) - k * 256) as u64;
                        mn = mn.min(bk.min);
                        mx = mx.max(bk.max);
                        let r = f64::from(rms_value(bk.rms));
                        sq += r * r * cnt as f64;
                        n += cnt;
                    }
                }
                let p = col.expect("column over audio");
                assert_eq!((p.min, p.max), (peak_value(mn), peak_value(mx)));
                assert!((f64::from(p.rms) - (sq / n as f64).sqrt()).abs() < 2e-4);
            }
        }
    }

    #[test]
    fn edge_cases_outside_inside_and_degenerate() {
        let start = t(800);
        let w = build(48_000, 2, start);
        let end = w.end();
        assert_eq!(w.duration(), Time::from_secs_int(1));
        // Before the first sample and after the last: nothing.
        assert_eq!(w.peaks(Time::ZERO..start, 4, Channels::All), vec![None; 4]);
        assert_eq!(
            w.peaks(end..end + Time::from_secs_int(5), 3, Channels::All),
            vec![None; 3]
        );
        // Reversed and empty ranges, zero width, a missing channel.
        assert_eq!(w.peaks(end..start, 2, Channels::All), vec![None; 2]);
        assert_eq!(w.peaks(start..start, 2, Channels::All), vec![None; 2]);
        assert!(w.peaks(start..end, 0, Channels::All).is_empty());
        assert_eq!(w.peaks(start..end, 2, Channels::One(2)), vec![None; 2]);
        // Zoomed far out: an hour across 10 columns puts the whole clip in the first one.
        let cols = w.peaks(Time::ZERO..Time::from_secs_int(3600), 10, Channels::All);
        assert!(cols[0].is_some() && cols[1..].iter().all(Option::is_none));
        let whole = w.peak(start..end, Channels::All).unwrap();
        assert_eq!(cols[0].unwrap(), whole);
        // A range straddling the start: the first half of the columns is empty.
        let cols = w.peaks(start - t(256 * 4)..start + t(256 * 4), 8, Channels::One(0));
        assert!(cols[..4].iter().all(Option::is_none));
        for (i, col) in cols[4..].iter().enumerate() {
            assert_eq!(col.unwrap().max, peak_value(w.buckets(0, 0)[i].max));
        }
        // Zoomed far in: ten columns over three samples all show the bucket they fall in.
        let cols = w.peaks(start + t(300)..start + t(303), 10, Channels::One(0));
        let b = w.buckets(0, 0)[1];
        assert!(cols.iter().all(|c| c.unwrap().max == peak_value(b.max)));
        // Exact rational times that don't land on samples still map exactly: 1/3 s.
        let third = Time::from_seconds(Rational::new(1, 3));
        let p = w.peak(start..start + third, Channels::One(0)).unwrap();
        let (lo, hi, _) = brute(0, 256 * 63, 0); // 16000 samples lie in buckets 0..63
        assert_eq!((p.min, p.max), (peak_value(lo), peak_value(hi)));
    }

    #[test]
    fn gaps_are_silence_overlaps_are_trimmed_and_jumps_stay_contiguous() {
        let format = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let constant = |start: Time, frames: usize, v: f32| AudioBlock {
            stream: 0,
            start,
            format,
            samples: Arc::from(vec![v; frames]),
        };
        let mut b = WaveformBuilder::new(format, 256).unwrap();
        b.push(&constant(t(800), 1024, 0.5)).unwrap();
        // A 256-sample gap, filled with silence.
        b.push(&constant(t(800 + 1024 + 256), 256, 0.5)).unwrap();
        // Overlaps the last 128 samples: only the new half is kept.
        b.push(&constant(t(800 + 1024 + 256 + 128), 256, -0.25))
            .unwrap();
        // One sample of jitter (1664 written so far) is not a gap.
        b.push(&constant(t(800 + 1664 + 1), 256, 0.5)).unwrap();
        // A ten-second jump is a discontinuity: kept contiguous.
        b.push(&constant(t(800 + 48_000 * 10), 256, 0.75)).unwrap();
        let w = b.finish().unwrap();
        assert_eq!(w.start(), t(800));
        assert_eq!(w.frames(), 1024 + 256 + 256 + 128 + 256 + 256);
        let buckets = w.buckets(0, 0);
        let maxes: Vec<i16> = buckets.iter().map(|b| b.max).collect();
        let q = quantize_peak;
        assert_eq!(
            maxes,
            vec![
                q(0.5),
                q(0.5),
                q(0.5),
                q(0.5),
                0,
                q(0.5),
                q(0.5),
                q(0.75),
                q(0.75)
            ]
        );
        // The silent gap, then the trimmed overlap sharing a bucket with the jittered block.
        assert_eq!((buckets[4].min, buckets[4].rms), (0, 0));
        assert_eq!(buckets[6].min, q(-0.25));
        assert_eq!(buckets[7].min, q(0.5));

        let mut bad = WaveformBuilder::new(format, 256).unwrap();
        assert!(bad.push(&block(Time::ZERO, 0, 10, 2)).is_err());
        assert!(WaveformBuilder::new(format, 0).is_err());
    }

    #[test]
    fn empty_streams_have_no_columns() {
        let w = WaveformBuilder::new(STEREO, 256).unwrap().finish().unwrap();
        assert_eq!(w.frames(), 0);
        assert_eq!(w.duration(), Time::ZERO);
        assert_eq!(
            w.peaks(Time::ZERO..Time::from_secs_int(1), 3, Channels::All),
            vec![None; 3]
        );
    }

    /// Mono blocks of one value at 48 kHz.
    fn constant(start: Time, frames: usize, v: f32) -> AudioBlock {
        AudioBlock {
            stream: 0,
            start,
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 1,
            },
            samples: Arc::from(vec![v; frames]),
        }
    }

    #[test]
    fn blocks_without_timestamps_are_kept_and_jumps_rebase_later_blocks() {
        let mono = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
        };
        let mut b = WaveformBuilder::new(mono, 256).unwrap();
        // A provider without timestamps stamps every block alike: none of it is an overlap.
        for _ in 0..4 {
            b.push(&constant(t(0), 512, 0.5)).unwrap();
        }
        assert_eq!(b.summarized(), t(2048));
        // A ten-second jump continues contiguously...
        let jump = 48_000 * 10;
        b.push(&constant(t(jump), 256, 0.25)).unwrap();
        // ...and later gaps and overlaps are measured from where it continued.
        b.push(&constant(t(jump + 512), 256, 0.25)).unwrap();
        b.push(&constant(t(jump + 768 - 128), 256, -0.25)).unwrap();
        let w = b.finish().unwrap();
        assert_eq!(w.frames(), 2048 + 256 + 256 + 256 + 128);
        let q = quantize_peak;
        let got: Vec<(i16, i16)> = w.buckets(0, 0).iter().map(|b| (b.min, b.max)).collect();
        let mut want = vec![(q(0.5), q(0.5)); 8];
        want.extend([
            (q(0.25), q(0.25)),
            (0, 0),
            (q(0.25), q(0.25)),
            (q(-0.25), q(-0.25)),
        ]);
        assert_eq!(got, want);
    }

    /// Builds `signal` in `format` from irregular blocks starting at `start`.
    fn build_in(format: AudioFormat, frames: u64, start: Time) -> Waveform {
        let ch = usize::from(format.channels);
        let rate = i64::from(format.sample_rate);
        let mut b = WaveformBuilder::new(format, base_bucket(format.sample_rate)).unwrap();
        let (mut n, mut size) = (0, 7);
        while n < frames {
            let len = size.min(frames - n);
            let samples: Vec<f32> = (n..n + len)
                .flat_map(|i| (0..ch).map(move |c| signal(i, c)))
                .collect();
            b.push(&AudioBlock {
                stream: 0,
                start: start + Time::from_seconds(Rational::new(n as i64, rate)),
                format,
                samples: Arc::from(samples),
            })
            .unwrap();
            n += len;
            size = (size * 5 + 11) % 2000 + 1;
        }
        b.finish().unwrap()
    }

    /// The columns a query must return for a range of whole samples `s0..s0 + len` split
    /// into `width` columns: each the combination of the base buckets under it.
    fn expected_columns(w: &Waveform, s0: i64, len: i64, width: i64) -> Vec<Option<(i16, i16)>> {
        let (span, frames) = (i64::from(w.bucket_samples()), w.frames() as i64);
        (0..width)
            .map(|i| {
                let a = (s0 * width + len * i).div_euclid(width).max(0);
                let b = (-(-(s0 * width + len * (i + 1))).div_euclid(width)).min(frames);
                if a >= b {
                    return None;
                }
                let (lo, hi) = ((a / span) as usize, ((b + span - 1) / span) as usize);
                let (mut mn, mut mx) = (i16::MAX, i16::MIN);
                for c in 0..w.channels() {
                    for bk in &w.buckets(0, c)[lo..hi] {
                        mn = mn.min(bk.min);
                        mx = mx.max(bk.max);
                    }
                }
                Some((mn, mx))
            })
            .collect()
    }

    #[test]
    fn other_rates_layouts_and_odd_time_denominators() {
        // 44.1 kHz in six channels: 235-sample buckets, an odd frame count, and a start on
        // a seventh of a second so every time has an odd denominator.
        let format = AudioFormat {
            sample_rate: 44_100,
            channels: 6,
        };
        let frames = 44_100 * 2 + 17;
        let start = Time::from_seconds(Rational::new(1, 7));
        let w = build_in(format, frames, start);
        assert_eq!((w.bucket_samples(), w.frames()), (235, frames));
        assert_eq!(
            w.end(),
            start + Time::from_seconds(Rational::new(frames as i64, 44_100))
        );
        for c in 0..6 {
            let buckets = w.buckets(0, c);
            assert_eq!(buckets.len(), frames.div_ceil(235) as usize);
            for (i, b) in buckets.iter().enumerate() {
                let a = i as u64 * 235;
                let (lo, hi, _) = brute(a, (a + 235).min(frames), usize::from(c));
                assert_eq!((b.min, b.max), (lo, hi), "channel {c} bucket {i}");
            }
        }
        let rate = Rational::from_int(44_100);
        let at = |s: i64| start + Time::from_seconds(Rational::new(s, 1) / rate);
        // A third of a second in (10/21 s from zero), for a second, over 37 columns; then
        // ranges straddling the start and the end, zoomed in and out.
        for (s0, len, width) in [
            (14_700, 44_100, 37),
            (-1000, 3000, 11),
            (frames as i64 - 500, 2000, 9),
            (5, 3, 40),
            (-44_100 * 60, 44_100 * 3600, 7),
        ] {
            let got: Vec<Option<(i16, i16)>> = w
                .peaks(at(s0)..at(s0 + len), width as u32, Channels::All)
                .iter()
                .map(|p| p.map(|p| (quantize_peak(p.min), quantize_peak(p.max))))
                .collect();
            assert_eq!(
                got,
                expected_columns(&w, s0, len, width),
                "{s0} + {len} / {width}"
            );
        }
        // Edges between samples, on a prime denominator: the first column still starts at
        // the first sample, and the whole stream is covered once.
        let tiny = Time::from_seconds(Rational::new(1, 1_000_003));
        let cols = w.peaks(start + tiny..w.end() + tiny, 3, Channels::One(5));
        assert!(cols.iter().all(Option::is_some));
        let whole = w.peak(start..w.end(), Channels::One(5)).unwrap();
        assert_eq!(
            cols.iter().map(|p| p.unwrap().max).fold(-1.0, f32::max),
            whole.max
        );
    }

    #[test]
    fn times_near_the_limits_never_panic() {
        // A first timestamp so late that the end doesn't fit: an error, not a panic.
        let mut b = WaveformBuilder::new(STEREO, 256).unwrap();
        b.push(&block(Time::from_secs_int(i64::MAX - 1), 0, 1000, 2))
            .unwrap();
        assert!(matches!(b.finish(), Err(WaveformError::Format(_))));
        // A block time that can't be measured from the first one is a discontinuity.
        let mut b = WaveformBuilder::new(STEREO, 256).unwrap();
        b.push(&block(Time::from_secs_int(-(i64::MAX - 1)), 0, 48_000, 2))
            .unwrap();
        b.push(&block(Time::from_secs_int(i64::MAX - 1), 48_000, 48_000, 2))
            .unwrap();
        let w = b.finish().unwrap();
        assert_eq!(w.frames(), 96_000);
        assert_eq!(w.end(), Time::from_secs_int(-(i64::MAX - 3)));

        // Queries whose exact edges overflow fall back to floating point and stay sensible.
        let w = build(48_000, 2, t(800));
        let far = Time::from_seconds(Rational::new(i64::MAX - 2, 999_999_937));
        let cols = w.peaks(-far..far, 10, Channels::All);
        assert!(cols[5].is_some() && cols.iter().flatten().count() == 1);
        let whole = w.peak(Time::from_secs_int(-1)..far, Channels::All).unwrap();
        assert_eq!(whole, w.peak(w.start()..w.end(), Channels::All).unwrap());
        // A sliver of the first sample on a huge odd denominator, in a thousand columns.
        let w = build(48_000, 2, Time::ZERO);
        let odd = Time::from_seconds(Rational::new(1, i64::MAX - 24));
        let cols = w.peaks(odd..odd + odd, 1000, Channels::One(0));
        let first = peak_value(w.buckets(0, 0)[0].max);
        assert!(cols.iter().all(|c| c.is_some_and(|p| p.max == first)));
    }
}
