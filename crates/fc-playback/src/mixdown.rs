//! Mixing a timeline's sound into interleaved samples, for playback and export.
//!
//! Two steps per block. [`TimelineAudio::prepare`] finds the parts heard in it, opens and
//! seeks decoders and decodes what they need: it may block, allocate and fail.
//! [`TimelineAudio::mix`] then only computes: it takes no lock, allocates nothing and calls
//! no decoder. Playback runs both on its feeder thread, ahead of the device; export runs them
//! one after the other for every frame. Both hear the same samples.
//!
//! # Placement
//!
//! Output sample `n` of a block is the timeline time `start + n / rate`, exactly. Each part
//! says which sample of its source that is ([`SourceMap`](fc_audio::SourceMap)), and sources
//! are decoded at their own rate, on their own sample grid. A clip at its own speed whose
//! source has the output's rate is copied sample by sample (starting on the nearest one);
//! every other speed or rate goes through one filter ([`Sinc`]), the pitch following the
//! speed. No sample depends on where blocks start or on what was mixed before, so blocks of
//! any size, seeks, splits and edits all give the same sound, and nothing drifts.
//!
//! Containers that round their times (Matroska's are milliseconds) say only to within that
//! where a decoder that sought is. Decoders make up for it where sound comes in frames of one
//! length; where it doesn't (Vorbis), a clip is that far off as a whole and never jumps, as it
//! stays with one decoder for as long as it plays.
//!
//! # Channels
//!
//! The mix is stereo. A mono source plays at its own level on both sides; sources with more
//! channels are mixed down by their decoder. An output with one channel gets the average of
//! the two, one with more gets them on its first two (front left and right).

mod ahead;
mod program;
mod reader;
mod waits;

use std::cmp::Reverse;
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use fc_audio::{Envelope, Mix, MixReport, Sinc, SourceMap, Stride, frames_in};
use fc_core::{Rational, Rounding, Time, TimeBase};
use fc_media::{AudioFormat, MediaError, ProviderRegistry};
use fc_timeline::Sequence;

use ahead::{Ahead, Opened};
pub(crate) use program::Program;
pub use program::too_fast_to_hear;
use program::{Part, Source};
use reader::{Reach, Reader};
use waits::Waits;

use crate::resolve::SourceResolver;

/// Open decoders kept beside the ones that are playing: of clips that just played and of
/// clips that come up. The least recently used beyond this are closed.
const MAX_IDLE: usize = 8;

/// Of those, the most that wait for clips that come up.
const MAX_AHEAD: usize = 6;

/// Filters kept for speeds and rates that recently played.
const MAX_FILTERS: usize = 8;

/// Decoded sound playback keeps behind the mix. An edit mixes what is queued for the device
/// again, from what is being heard on; with this it needs no seek.
pub(crate) fn playback_history() -> Time {
    Time::from_seconds(Rational::new(1, 2))
}

/// How long before a clip is heard playback opens a decoder for it, and how much of its sound
/// that decodes.
fn ahead() -> Time {
    Time::from_secs_int(2)
}
const FIRST_SAMPLES_PER_SEC: u32 = 10;

/// A source whose sound couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFailure {
    pub path: PathBuf,
    pub message: String,
}

/// The block being mixed.
#[derive(Debug, Clone, Copy)]
struct Block {
    format: AudioFormat,
    start: Time,
    frames: usize,
}

/// One part's share of a block: how to mix it once its samples are decoded.
#[derive(Debug, Clone)]
struct Piece {
    /// Its place among the block's parts. They are added up in this order, whichever was
    /// decoded first: the sum of floats depends on it.
    order: usize,
    /// Which reader has the samples.
    reader: usize,
    /// Frames of the block the part is heard on.
    frames: Range<usize>,
    stride: Stride,
    /// The filter to read the source with, or `None` to copy its samples.
    filter: Option<usize>,
    envelope: Envelope,
}

/// A piece without a reader yet.
#[derive(Debug)]
struct Waiting {
    /// `reader` isn't known yet.
    piece: Piece,
    source: Arc<Source>,
    /// The part's own map and extent, which tell it from others of its file.
    map: SourceMap,
    timeline: Range<Time>,
    /// The source samples it needs, and how many before them to keep.
    needs: Range<i64>,
    history: i64,
}

/// Which decoder to read a part with, the best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Choice {
    /// The one that read this part up to here.
    Own,
    /// The one that read the clip this one carries on, as the other half of a split clip does.
    Before,
    /// Any other, by how it gets here.
    Other(Reach),
}

impl Waiting {
    /// How well `reader` suits this part, if it gets there without a seek.
    fn choice(&self, reader: &Reader) -> Option<Choice> {
        if reader.source != self.source {
            return None;
        }
        let reach = reader.reach(self.needs.start)?;
        Some(match (&reader.part, reach) {
            (Some((map, timeline)), Reach::Here(_)) if *map == self.map => {
                if *timeline == self.timeline {
                    Choice::Own
                } else {
                    Choice::Before
                }
            }
            _ => Choice::Other(reach),
        })
    }
}

#[derive(Debug)]
struct Filter {
    sinc: Sinc,
    /// Source samples per output sample. Everything up to 1 shares one filter.
    ratio: f64,
    used: u64,
}

/// Renders timeline audio. Keeps decoders open, so consecutive blocks decode sequentially.
pub struct TimelineAudio {
    providers: ProviderRegistry,
    originals: bool,
    /// Decoded sound to keep behind each block.
    history: Time,
    /// Decoders being opened for clips that come up soon (playback only).
    ahead: Ahead,
    readers: Vec<Reader>,
    filters: Vec<Filter>,
    /// Sources that failed to open or decode. Not retried until playback jumps (a seek or a
    /// new start), so a broken file costs one attempt instead of one per block.
    failed: HashSet<Arc<Source>>,
    failure: Option<AudioFailure>,
    block: Option<Block>,
    pieces: Vec<Piece>,
    /// Parts of the block being prepared that have no reader yet.
    waiting: Vec<Waiting>,
    /// Clips that come up without a reader: when, and the first samples they need.
    missing: Vec<(Time, Arc<Source>, Range<i64>)>,
    /// Filter coefficients for one sample.
    row: Vec<f32>,
    /// One piece's samples.
    scratch: Vec<f32>,
    /// The stereo mix, for outputs that aren't stereo.
    stereo: Vec<f32>,
    /// Where the last block ended, to notice jumps.
    last_end: Option<Time>,
    /// Blocks prepared: when each reader and filter was last used.
    turn: u64,
    /// For the files read, until somebody asks.
    pub(crate) waits: Waits,
    pub seeks: u64,
    pub decode_errors: u64,
}

impl std::fmt::Debug for TimelineAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimelineAudio")
            .field("sources", &self.readers.len())
            .field("originals", &self.originals)
            .finish()
    }
}

/// Grows `v` to at least `len` elements.
fn reserve(v: &mut Vec<f32>, len: usize) {
    if v.len() < len {
        v.resize(len, 0.0);
    }
}

impl TimelineAudio {
    /// `originals`: read sound from the original files (export) instead of preview sources.
    pub fn new(providers: ProviderRegistry, originals: bool) -> TimelineAudio {
        TimelineAudio {
            providers,
            originals,
            history: Time::ZERO,
            ahead: Ahead::default(),
            readers: Vec::new(),
            filters: Vec::new(),
            failed: HashSet::new(),
            failure: None,
            block: None,
            pieces: Vec::new(),
            waiting: Vec::new(),
            missing: Vec::new(),
            row: Vec::new(),
            scratch: Vec::new(),
            stereo: Vec::new(),
            last_end: None,
            turn: 0,
            waits: Waits::default(),
            seeks: 0,
            decode_errors: 0,
        }
    }

    /// A mixer that can mix up to `history` before the last block again without seeking.
    pub(crate) fn with_history(self, history: Time) -> TimelineAudio {
        TimelineAudio { history, ..self }
    }

    /// Closes every decoder.
    pub(crate) fn forget_sources(&mut self) {
        self.readers.clear();
        self.pieces.clear();
        self.jump();
    }

    /// Playback goes on somewhere else: sources that failed are tried again from the next
    /// block on, and decoders still being opened are not waited for.
    pub(crate) fn jump(&mut self) {
        self.collect_opened();
        self.failed.clear();
        self.last_end = None;
        self.ahead.cancel();
    }

    /// Open decoders.
    pub(crate) fn sources(&self) -> usize {
        self.readers.len()
    }

    /// Closes the decoders `seq` no longer needs: of sources with no clip on its audio
    /// tracks. `rate` is the output's.
    pub(crate) fn release_unused(
        &mut self,
        seq: &Sequence,
        resolver: &dyn SourceResolver,
        rate: u32,
    ) {
        self.collect_opened();
        if self.readers.is_empty() {
            return;
        }
        let used = program::sources(seq, resolver, self.originals, rate);
        self.readers.retain(|r| used.contains(&*r.source));
        self.pieces.clear();
    }

    /// The latest source that couldn't be opened or decoded.
    pub fn failure(&self) -> Option<&AudioFailure> {
        self.failure.as_ref()
    }

    /// What `seq` sounds like within `range`, for [`TimelineAudio::prepare_program`].
    pub(crate) fn compile(
        &self,
        seq: &Sequence,
        range: Range<Time>,
        resolver: &dyn SourceResolver,
        rate: u32,
    ) -> Program {
        Program::compile(seq, range, resolver, self.originals, rate)
    }

    /// Mixes `[start, start + len)` of `seq` into `out` (resized to fit) in `format`.
    ///
    /// A source that can't be opened or decoded is silent and counted in `decode_errors`
    /// ([`TimelineAudio::failure`] says which); it is tried again when `start` isn't where
    /// the last block ended.
    pub fn render(
        &mut self,
        seq: &Sequence,
        resolver: &dyn SourceResolver,
        format: AudioFormat,
        start: Time,
        len: Time,
        out: &mut Vec<f32>,
    ) {
        let samples = self.prepare(seq, resolver, format, start, len);
        out.resize(samples, 0.0);
        self.mix(out);
    }

    /// Gets everything ready to mix `[start, start + len)` of `seq` in `format`, and returns
    /// how many samples [`TimelineAudio::mix`] will write.
    pub fn prepare(
        &mut self,
        seq: &Sequence,
        resolver: &dyn SourceResolver,
        format: AudioFormat,
        start: Time,
        len: Time,
    ) -> usize {
        let rate = i64::from(format.sample_rate.max(1));
        let frames = (len.seconds() * Rational::from_int(rate)).round().max(0);
        if self.last_end != Some(start) {
            self.jump();
        }
        self.last_end = Some(start + len);
        let end = start + Time::from_ticks(frames, TimeBase::new(1, rate));
        let program = self.compile(seq, start..end, resolver, format.sample_rate);
        self.prepare_program(&program, format, start, frames as usize)
    }

    /// [`TimelineAudio::prepare`] for `frames` frames of a compiled timeline. Sources that
    /// failed stay silent until [`TimelineAudio::jump`].
    pub(crate) fn prepare_program(
        &mut self,
        program: &Program,
        format: AudioFormat,
        start: Time,
        frames: usize,
    ) -> usize {
        self.turn += 1;
        self.pieces.clear();
        self.waiting.clear();
        self.block = Some(Block {
            format,
            start,
            frames,
        });
        let rate = format.sample_rate.max(1);
        let end = start + Time::from_ticks(frames as i64, TimeBase::new(1, i64::from(rate)));
        for part in program.heard(&(start..end)) {
            let heard = frames_in(start, rate, frames, &part.timeline);
            if heard.is_empty() || self.failed.contains(&part.source) {
                continue;
            }
            let (stride, filter, needs) = self.needs(part, start, rate, &heard);
            self.waiting.push(Waiting {
                piece: Piece {
                    order: self.waiting.len(),
                    reader: 0,
                    frames: heard,
                    stride,
                    filter,
                    envelope: part.envelope,
                },
                source: Arc::clone(&part.source),
                map: part.map,
                timeline: part.timeline.clone(),
                needs,
                history: part.map.span(self.history),
            });
        }
        self.collect_opened();
        self.assign_readers();
        self.pieces.sort_unstable_by_key(|p| p.order);
        self.close_idle();
        self.reserve();
        frames * usize::from(format.channels)
    }

    /// How to read `part` on the frames `heard` of a block that starts at `start`, and the
    /// source samples that takes.
    fn needs(
        &mut self,
        part: &Part,
        start: Time,
        rate: u32,
        heard: &Range<usize>,
    ) -> (Stride, Option<usize>, Range<i64>) {
        let stride = part.map.stride(start, rate);
        let (first, last) = (heard.start as i64, heard.end as i64);
        if part.map.is_unit(rate) {
            let at = stride.nearest(first);
            return (stride, None, at..at + (last - first));
        }
        let f = self.filter(stride.ratio());
        let needs = self.filters[f].sinc.needs(&stride, first..last);
        (stride, Some(f), needs)
    }

    /// Gets decoders ready for the clips of `program` that begin within the next while after
    /// `from`, where the next block starts, on a thread of their own.
    pub(crate) fn look_ahead(&mut self, program: &Program, format: AudioFormat, from: Time) {
        self.collect_opened();
        let rate = format.sample_rate.max(1);
        let mut ready = 0;
        self.missing.clear();
        for part in program.heard(&(from..from + ahead())) {
            if part.timeline.start <= from || self.failed.contains(&part.source) {
                continue;
            }
            let until = (part.timeline.start - from)
                .to_ticks(TimeBase::new(1, i64::from(rate)), Rounding::Up)
                .max(0) as usize;
            let first_samples = (rate / FIRST_SAMPLES_PER_SEC).max(1) as usize;
            let heard = frames_in(from, rate, until + first_samples, &part.timeline);
            if heard.is_empty() {
                continue;
            }
            let (_, _, needs) = self.needs(part, from, rate, &heard);
            let at_hand = self
                .readers
                .iter_mut()
                .find(|r| r.source == part.source && r.reach(needs.start).is_some());
            if let Some(r) = at_hand {
                // Not to be closed, nor sent elsewhere, before its clip comes.
                r.used = self.turn;
                ready += 1;
            } else if !self.ahead.expects(&part.source, needs.start) {
                let missing = (part.timeline.start, Arc::clone(&part.source), needs);
                self.missing.push(missing);
            }
        }
        // The first to be heard first, whatever its track.
        self.missing
            .sort_unstable_by_key(|(start, ..)| Reverse(*start));
        while let Some((_, source, needs)) = self.missing.pop() {
            if ready + self.ahead.asked() < MAX_AHEAD {
                let spare = self.idle_reader(&source).map(|i| self.take_reader(i));
                self.ahead.ask(&self.providers, &source, spare, needs);
            }
        }
    }

    /// Takes in the decoders that were opened ahead.
    fn collect_opened(&mut self) {
        while let Some(opened) = self.ahead.next() {
            self.take_opened(opened);
        }
    }

    fn take_opened(&mut self, opened: Opened) {
        match opened.reader {
            Ok((mut reader, sought)) => {
                self.seeks += u64::from(sought);
                // Newer than any that is idle, and free for this block.
                reader.used = self.turn.saturating_sub(1);
                self.readers.push(reader);
            }
            Err(e) => self.fail(&opened.source, &e),
        }
    }

    /// The index of a filter for `ratio` source samples per output sample.
    fn filter(&mut self, ratio: f64) -> usize {
        let ratio = ratio.max(1.0);
        let i = match self.filters.iter().position(|f| f.ratio == ratio) {
            Some(i) => i,
            None => {
                let new = Filter {
                    sinc: Sinc::new(ratio),
                    ratio,
                    used: 0,
                };
                // In place of the least recently used one, if this block doesn't need it.
                let idle = (0..self.filters.len())
                    .filter(|&i| self.filters[i].used < self.turn)
                    .min_by_key(|&i| self.filters[i].used);
                match idle {
                    Some(i) if self.filters.len() >= MAX_FILTERS => {
                        self.filters[i] = new;
                        i
                    }
                    _ => {
                        self.filters.push(new);
                        self.filters.len() - 1
                    }
                }
            }
        };
        self.filters[i].used = self.turn;
        i
    }

    /// Finds or opens a decoder for every waiting part and decodes what the part needs: first
    /// the parts that carry on with the one they had, then the others that need no seek. Two
    /// parts of one file (a crossfade between two takes, or a clip doubled on another track)
    /// get a decoder each.
    fn assign_readers(&mut self) {
        while !self.waiting.is_empty() {
            let closest = self
                .waiting
                .iter()
                .enumerate()
                .flat_map(|(w, waiting)| {
                    self.readers
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.used < self.turn)
                        .filter_map(move |(i, r)| Some((waiting.choice(r)?, w, i)))
                })
                .min();
            let (w, idle) = match closest {
                Some((_, w, i)) => (w, Some(i)),
                None => {
                    let first = &self.waiting[0];
                    let since = Instant::now();
                    let waited = self.ahead.wait_for(&first.source, first.needs.start);
                    if let Some(opened) = waited {
                        self.waits.note(&first.source, since);
                        self.take_opened(opened);
                        continue;
                    }
                    (0, self.idle_reader(&first.source))
                }
            };
            let Waiting {
                piece,
                source,
                map,
                timeline,
                needs,
                history,
            } = self.waiting.remove(w);
            let since = Instant::now();
            let reader = match idle {
                Some(i) => i,
                None => match Reader::open(&self.providers, Arc::clone(&source)) {
                    Ok(r) => {
                        self.readers.push(r);
                        self.readers.len() - 1
                    }
                    Err(e) => {
                        self.fail(&source, &e);
                        continue;
                    }
                },
            };
            let r = &mut self.readers[reader];
            r.used = self.turn;
            r.part = Some((map, timeline));
            let covered = r.cover(needs, history);
            self.waits.note(&source, since);
            match covered {
                Ok(sought) => self.seeks += u64::from(sought),
                Err(e) => {
                    self.fail(&source, &e);
                    continue;
                }
            }
            self.pieces.push(Piece { reader, ..piece });
        }
        if !self.failed.is_empty() {
            self.drop_failed();
        }
    }

    /// The least recently used decoder of `source` that nothing in this block uses.
    fn idle_reader(&self, source: &Source) -> Option<usize> {
        (0..self.readers.len())
            .filter(|&i| self.readers[i].used < self.turn && *self.readers[i].source == *source)
            .min_by_key(|&i| self.readers[i].used)
    }

    /// Notes that `source` can't be read. Its other parts in this block go silent too.
    fn fail(&mut self, source: &Arc<Source>, error: &MediaError) {
        self.decode_errors += 1;
        self.failure = Some(AudioFailure {
            path: source.path.clone(),
            message: error.to_string(),
        });
        self.failed.insert(Arc::clone(source));
        self.waiting.retain(|w| w.source != *source);
    }

    /// Takes a reader out, with the pieces that read from it.
    fn take_reader(&mut self, i: usize) -> Reader {
        self.pieces.retain_mut(|p| {
            let kept = p.reader != i;
            p.reader -= usize::from(p.reader > i);
            kept
        });
        self.readers.remove(i)
    }

    fn drop_failed(&mut self) {
        for i in (0..self.readers.len()).rev() {
            if self.failed.contains(&self.readers[i].source) {
                self.take_reader(i);
            }
        }
    }

    /// Closes the least recently used decoders beyond [`MAX_IDLE`], keeping every one this
    /// block uses.
    fn close_idle(&mut self) {
        loop {
            let idle = || (0..self.readers.len()).filter(|&i| self.readers[i].used < self.turn);
            if idle().count() <= MAX_IDLE {
                return;
            }
            if let Some(oldest) = idle().min_by_key(|&i| self.readers[i].used) {
                self.take_reader(oldest);
            }
        }
    }

    /// Room for everything [`TimelineAudio::mix`] writes.
    fn reserve(&mut self) {
        let Some(block) = self.block else { return };
        let longest = self.pieces.iter().map(|p| p.frames.len()).max();
        reserve(&mut self.scratch, longest.unwrap_or(0) * 2);
        if block.format.channels != 2 {
            reserve(&mut self.stereo, block.frames * 2);
        }
        let taps = self
            .pieces
            .iter()
            .filter_map(|p| Some(self.filters[p.filter?].sinc.taps()));
        reserve(&mut self.row, taps.max().unwrap_or(0));
    }

    /// Mixes the block prepared last into `out`, which has the length
    /// [`TimelineAudio::prepare`] returned (anything past it is silence). Mixing the same
    /// block again gives the same samples. Takes no lock, allocates nothing and doesn't
    /// decode.
    pub fn mix(&mut self, out: &mut [f32]) -> MixReport {
        let Some(block) = self.block else {
            out.fill(0.0);
            return MixReport::default();
        };
        let channels = usize::from(block.format.channels);
        let (out, rest) = out.split_at_mut(out.len().min(block.frames * channels));
        rest.fill(0.0);
        if channels == 2 {
            return self.mix_stereo(out, block);
        }
        let mut stereo = std::mem::take(&mut self.stereo);
        let mixed = &mut stereo[..block.frames * 2];
        let report = self.mix_stereo(mixed, block);
        spread(mixed, out, channels);
        self.stereo = stereo;
        report
    }

    fn mix_stereo(&mut self, out: &mut [f32], block: Block) -> MixReport {
        let format = AudioFormat {
            channels: 2,
            ..block.format
        };
        let Ok(mut mix) = Mix::new(out, format, block.start) else {
            // Only a length that isn't whole frames, which `prepare` never returns.
            return MixReport::default();
        };
        for piece in &self.pieces {
            let reader = &self.readers[piece.reader];
            let (first, frames) = (piece.frames.start as i64, piece.frames.len());
            let channels = reader.channels();
            let scratch = &mut self.scratch[..frames * 2];
            let samples: &[f32] = match piece.filter {
                None => {
                    let at = piece.stride.nearest(first);
                    // `prepare` decoded exactly these.
                    let Some(own) = reader.read(at..at + frames as i64) else {
                        continue;
                    };
                    if channels == 2 {
                        own
                    } else {
                        scratch[..frames].copy_from_slice(own);
                        fan_out(scratch);
                        scratch
                    }
                }
                Some(f) => {
                    let sinc = &self.filters[f].sinc;
                    let (window, start) = reader.window();
                    let row = &mut self.row[..sinc.taps()];
                    let out = &mut scratch[..frames * channels];
                    sinc.read(window, start, channels, &piece.stride, first, row, out);
                    if channels == 1 {
                        fan_out(scratch);
                    }
                    scratch
                }
            };
            // Whole stereo frames, always.
            let _ = mix.add_at(first, samples, None, piece.envelope);
        }
        mix.finish()
    }
}

/// Turns the mono samples in the first half of `stereo` into stereo frames, in place.
fn fan_out(stereo: &mut [f32]) {
    for i in (0..stereo.len() / 2).rev() {
        let s = stereo[i];
        stereo[2 * i] = s;
        stereo[2 * i + 1] = s;
    }
}

/// Puts a stereo mix on an output with `channels` channels (see the module docs).
fn spread(stereo: &[f32], out: &mut [f32], channels: usize) {
    if channels == 0 {
        return;
    }
    let (frames, _) = stereo.as_chunks::<2>();
    for ([left, right], out) in frames.iter().zip(out.chunks_exact_mut(channels)) {
        match out {
            [mono] => *mono = (left + right) * 0.5,
            [l, r, others @ ..] => {
                (*l, *r) = (*left, *right);
                others.fill(0.0);
            }
            [] => {}
        }
    }
}

#[cfg(test)]
mod tests;
