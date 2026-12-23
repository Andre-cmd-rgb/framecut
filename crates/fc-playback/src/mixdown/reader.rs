//! One sound decoder and a window of its latest samples, on the stream's own sample grid:
//! sample `n` is the one at media time `n / rate`. Holes in the stream, and everything
//! before and after it, are silence.

use std::ops::Range;
use std::sync::Arc;

use fc_audio::SourceMap;
use fc_core::{Rounding, Time, TimeBase};
use fc_media::{AudioBlock, AudioSession, MediaError, ProviderRegistry};

use super::program::Source;

/// How far a block's timestamp may be from where the last block ended and still follow it
/// without a break: containers with coarse timestamps (Matroska counts milliseconds) round
/// every one of them. A larger difference is a real hole or jump, and is kept.
fn jitter(rate: i64) -> i64 {
    (rate / 200).max(1)
}

/// Decoding through a forward jump up to this long beats seeking.
fn decode_through(rate: i64) -> i64 {
    rate
}

#[derive(Debug)]
pub(crate) struct Reader {
    pub source: Arc<Source>,
    session: Box<dyn AudioSession>,
    channels: usize,
    rate: i64,
    /// Interleaved samples of `start..end`, behind `skip` frames no longer needed.
    samples: Vec<f32>,
    skip: usize,
    start: i64,
    end: i64,
    /// Where the next decoded block goes if it follows on: right after the last one. `None`
    /// before the first block and after a seek, when its timestamp alone says.
    follows: Option<i64>,
    /// A decoded block that starts at this sample and hasn't been put in the window yet.
    pending: Option<(i64, AudioBlock)>,
    /// Nothing has been decoded yet, so where the stream starts isn't known.
    fresh: bool,
    ended: bool,
    /// When this was last used, by the owner's count.
    pub used: u64,
    /// The part it was last used for: its map and its extent.
    pub part: Option<(SourceMap, Range<Time>)>,
}

/// How a reader would get to a position, cheapest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reach {
    /// It is in the window, or next: how far from the window's end.
    Here(u64),
    /// By decoding on, or it is known to be silent: how far.
    Ahead(u64),
}

impl Reader {
    pub fn open(providers: &ProviderRegistry, source: Arc<Source>) -> Result<Reader, MediaError> {
        let session =
            providers.open_audio_with(&source.path, source.stream, source.format, source.damage)?;
        Ok(Reader {
            channels: usize::from(source.format.channels.max(1)),
            rate: i64::from(source.format.sample_rate.max(1)),
            source,
            session,
            samples: Vec::new(),
            skip: 0,
            start: 0,
            end: 0,
            follows: None,
            pending: None,
            fresh: true,
            ended: false,
            used: 0,
            part: None,
        })
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The window: its samples and the first one's number.
    pub fn window(&self) -> (&[f32], i64) {
        (&self.samples[self.skip * self.channels..], self.start)
    }

    /// The samples `range`, which [`Reader::cover`] made sure of. `None` outside the window.
    pub fn read(&self, range: Range<i64>) -> Option<&[f32]> {
        if range.start < self.start || range.end > self.end || range.start > range.end {
            return None;
        }
        let at = |n: i64| ((n - self.start) as usize + self.skip) * self.channels;
        self.samples.get(at(range.start)..at(range.end))
    }

    /// Where the next samples come from: everything between the window and it is silence.
    fn frontier(&self) -> i64 {
        match (&self.pending, self.follows) {
            (Some((at, _)), _) => (*at).max(self.end),
            (None, Some(at)) => at.max(self.end),
            (None, None) => self.end,
        }
    }

    /// How sample `from` can be reached without seeking, if it can.
    pub fn reach(&self, from: i64) -> Option<Reach> {
        if self.fresh {
            return None;
        }
        if (self.start..=self.end).contains(&from) {
            return Some(Reach::Here(self.end.abs_diff(from)));
        }
        let near = self.ended && self.pending.is_none()
            || from <= self.frontier().saturating_add(decode_through(self.rate));
        (from > self.end && near).then(|| Reach::Ahead(self.end.abs_diff(from)))
    }

    /// Makes sure the window holds the samples `want`, and still those up to `history`
    /// before them that it had. Returns whether it had to seek.
    pub fn cover(&mut self, want: Range<i64>, history: i64) -> Result<bool, MediaError> {
        let mut sought = false;
        let from = want.start;
        if self.fresh {
            // The first block says where the stream starts: from there, or just after it,
            // no seek is needed.
            self.pull()?;
            self.fresh = false;
            self.restart(from);
            sought = !self.ended && from > self.frontier_after(from);
        } else if !(self.start..=self.end).contains(&from) {
            sought = self.reach(from).is_none();
            self.restart(from);
        }
        if sought {
            self.seek(from)?;
        }
        self.forget_before(from.saturating_sub(history));
        while self.end < want.end {
            if self.pending.is_none() && !self.ended {
                self.pull()?;
            }
            self.take(want.end);
        }
        Ok(sought)
    }

    /// The furthest sample worth decoding to from here instead of seeking.
    fn frontier_after(&self, from: i64) -> i64 {
        self.pending
            .as_ref()
            .map_or(from, |(at, _)| *at)
            .saturating_add(decode_through(self.rate))
    }

    /// Empties the window and moves it to `at`. Whatever was decoded past it stays pending.
    fn restart(&mut self, at: i64) {
        self.samples.clear();
        self.skip = 0;
        self.start = at;
        self.end = at;
    }

    fn seek(&mut self, to: i64) -> Result<(), MediaError> {
        self.pending = None;
        self.follows = None;
        self.ended = false;
        // From a little before: by rounded times, a block can end before `to` and the next one
        // start after it, though no sound is missing between them. Nothing is decoded before
        // zero.
        let early = to.saturating_sub(jitter(self.rate)).max(0);
        let time = Time::checked_from_ticks(early, TimeBase::new(1, self.rate)).map_err(|_| {
            MediaError::Unsupported(format!("sample {to} is too far into the file"))
        })?;
        self.session.seek(time)
    }

    /// Decodes the next block into `pending`, or notes the stream's end.
    fn pull(&mut self) -> Result<(), MediaError> {
        let Some(block) = self.session.next_block()? else {
            self.ended = true;
            return Ok(());
        };
        if block.format != self.source.format || !block.samples.len().is_multiple_of(self.channels)
        {
            return Err(MediaError::Unsupported(format!(
                "the decoder gave {:?} instead of {:?}",
                block.format, self.source.format
            )));
        }
        let stamped = sample_at(block.start, self.rate);
        let at = match self.follows {
            Some(next) if next.abs_diff(stamped) <= jitter(self.rate).unsigned_abs() => next,
            _ => stamped,
        };
        self.follows = Some(at.saturating_add(block.frames() as i64));
        self.pending = Some((at, block));
        Ok(())
    }

    /// Moves the pending block into the window, after silence up to it. If it starts at or
    /// after `limit` it stays pending, and after the stream's end there is only silence:
    /// either way the window then ends at `limit`.
    fn take(&mut self, limit: i64) {
        let at = match &self.pending {
            Some((at, _)) => *at,
            None if self.ended => i64::MAX,
            None => return,
        };
        if at > self.end {
            let silent = (at.min(limit) - self.end).max(0);
            self.samples
                .resize(self.samples.len() + silent as usize * self.channels, 0.0);
            self.end += silent;
        }
        if at > self.end {
            return;
        }
        if let Some((_, block)) = self.pending.take() {
            // Samples the window already passed are not needed (or overlap the last block).
            let passed = ((self.end - at) as usize).min(block.frames());
            self.samples
                .extend_from_slice(&block.samples[passed * self.channels..]);
            self.end += (block.frames() - passed) as i64;
        }
    }

    fn forget_before(&mut self, at: i64) {
        let drop = (at.min(self.end) - self.start).max(0);
        self.start += drop;
        self.skip += drop as usize;
        // Moves what is left only once as much was dropped, so each sample moves about once.
        if self.skip * self.channels * 2 > self.samples.len() {
            self.samples.drain(..self.skip * self.channels);
            self.skip = 0;
        }
    }
}

/// The sample of a stream at `rate` nearest media time `time`, kept far from `i64`'s ends.
fn sample_at(time: Time, rate: i64) -> i64 {
    const FAR: i64 = i64::MAX / 4;
    // Whole seconds first, so an absurd timestamp can't overflow the product.
    let seconds = time.as_secs_f64();
    if seconds.abs() * rate as f64 > FAR as f64 {
        return if seconds < 0.0 { -FAR } else { FAR };
    }
    time.to_ticks(TimeBase::new(1, rate), Rounding::Nearest)
}
