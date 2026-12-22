//! The prewarm horizon: what starts contributing within the next stretch of playback.

use std::time::Duration;

use fc_core::{ClipId, MediaId, Rational, Time};

use super::cursors::wanted_frames;
use super::{Evaluator, Input, Program, ProgramId, RunId, Slot, SourceEntry, TitleId};

/// A run to prepare: its source time at its first contributing frame, handles included.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Prewarm {
    pub run: RunId,
    pub clip: ClipId,
    pub media: MediaId,
    /// The frame it first contributes to: its deadline.
    pub frame: i64,
    pub source_time: Time,
    pub speed: Rational,
}

impl Prewarm {
    /// Where to position its decoder: the media time that frame asks `source` for.
    pub fn media_time(&self, source: &SourceEntry) -> Time {
        source.media_time(self.source_time, self.speed)
    }
}

/// A title coming into view: rasterize it before `frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TitleNeed {
    pub title: TitleId,
    pub frame: i64,
}

/// Scans frames as they enter the prewarm window ahead of the playhead, evaluating each once,
/// so a short clip between two cuts is seen too (a single look ahead would miss it). Names
/// each run when it starts contributing (again, after a pause in its contribution) and each
/// title when it comes into view, in deadline order. Seed it on start and seek; advance it as
/// frames are decoded. Allocates nothing once its lists have grown.
#[derive(Debug)]
pub struct Horizon {
    program: ProgramId,
    epoch: u64,
    /// Frames ahead of the playhead to look.
    window: i64,
    /// The next frame to scan.
    next: i64,
    end: i64,
    /// Runs seen contributing, with the last frame they did.
    runs: Vec<(RunId, i64)>,
    titles: Vec<(TitleId, i64)>,
    /// Most distinct runs one scanned frame needs.
    peak: u16,
    scratch: Slot,
}

impl Horizon {
    /// A horizon over `program` looking `window` ahead (the engine's prewarm time, 1.5 s by
    /// default), rounded up to whole frames.
    pub fn new(program: &Program, window: Duration) -> Horizon {
        let tracks = program.video_tracks().max(1);
        Horizon {
            program: program.id(),
            epoch: 0,
            window: i64::from(wanted_frames(window, program.frame_rate())),
            next: 0,
            end: program.frames(),
            runs: Vec::with_capacity(4 * tracks),
            titles: Vec::with_capacity(2 * tracks),
            peak: 0,
            scratch: program.slot(),
        }
    }

    /// Starts scanning at frame `from` (start or seek) in `epoch`: everything is new again.
    pub fn seed(&mut self, epoch: u64, from: i64) {
        self.epoch = epoch;
        self.next = from.max(0);
        self.runs.clear();
        self.titles.clear();
        self.peak = 0;
    }

    pub fn program(&self) -> ProgramId {
        self.program
    }

    /// Most distinct runs any frame scanned since the seed needs: announce it to the
    /// [`super::CursorPool::expect`] so queues are sized for the overlap before opening.
    pub fn peak(&self) -> u16 {
        self.peak
    }

    /// The titles in view in the frames scanned, except ones over before the playhead: the
    /// ones to keep resident.
    pub fn titles(&self) -> impl Iterator<Item = TitleId> + '_ {
        self.titles.iter().map(|&(title, _)| title)
    }

    /// The first frame not scanned yet.
    pub fn scanned_to(&self) -> i64 {
        self.next
    }

    /// Scans the frames that entered the window now that the playhead is at `playhead`,
    /// appending runs that start contributing to `runs` and titles coming into view to
    /// `titles`, in deadline order. `eval` must evaluate this horizon's program.
    pub fn advance(
        &mut self,
        eval: &mut Evaluator<'_>,
        playhead: i64,
        runs: &mut Vec<Prewarm>,
        titles: &mut Vec<TitleNeed>,
    ) {
        debug_assert_eq!(eval.program().id(), self.program);
        let last = playhead.saturating_add(self.window).min(self.end - 1);
        // A late producer can resume at the clock, beyond the previous window. Don't
        // schedule expired cuts or prime a continuing run from a frame already skipped.
        self.next = self.next.max(playhead);
        // Runs and titles that stopped before the playhead are done with.
        self.runs.retain(|&(_, f)| f + 1 >= playhead);
        self.titles.retain(|&(_, f)| f + 1 >= playhead);
        while self.next <= last {
            let n = self.next;
            self.next += 1;
            eval.evaluate_into(n, self.epoch, &mut self.scratch);
            let mut distinct = 0u16;
            for (i, r) in self.scratch.requests.iter().enumerate() {
                if !self.scratch.requests[..i].iter().any(|o| o.run == r.run) {
                    distinct += 1;
                }
                if first_again(&mut self.runs, r.run, n) {
                    let sides = self.scratch.layers.iter().flat_map(|l| l.sides());
                    let mut speeds = sides.filter(|s| s.clip == r.clip).map(|s| s.speed);
                    runs.push(Prewarm {
                        run: r.run,
                        clip: r.clip,
                        media: r.media,
                        frame: n,
                        source_time: r.source_time,
                        speed: speeds.next().unwrap_or(Rational::ONE),
                    });
                }
            }
            self.peak = self.peak.max(distinct);
            for side in self.scratch.layers.iter().flat_map(|l| l.sides()) {
                if let Input::Title(title) = side.input
                    && first_again(&mut self.titles, title, n)
                {
                    titles.push(TitleNeed { title, frame: n });
                }
            }
        }
    }
}

/// Records that `id` contributes at frame `n`; true when it didn't on the frame before.
fn first_again<T: PartialEq + Copy>(seen: &mut Vec<(T, i64)>, id: T, n: i64) -> bool {
    match seen.iter_mut().find(|(s, _)| *s == id) {
        Some((_, last)) => {
            let again = n > *last + 1;
            *last = n;
            again
        }
        None => {
            seen.push((id, n));
            true
        }
    }
}
