//! Decoder sessions per run, within one ledger, and pooled frame leases.
//!
//! Every run (see [`RunId`]) that contributes to a frame decodes with its own session, so two
//! parts of one file in a dissolve each decode forward without seeking. The pool keeps one
//! ledger of every session it holds, active, opening, ready or idle, and of the decoded
//! surfaces they may hold ([`CompositionLimits`]): a run's session is charged
//! [`CompositionLimits::held_per_run`] surfaces from open to close. Live runs are reserved
//! before idle sessions are switched or evicted, and a live session is never evicted.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fc_core::{ClipId, FrameRate, Rational, Time};
use fc_media::{
    DecodeControl, DecodePreferences, FrameData, MediaError, ProviderRegistry, VideoFrame,
    VideoSessionInfo,
};
use fc_power::CompositionLimits;

use super::history::History;
use super::{
    Picture, PictureKey, PictureState, ProgramId, Request, RunId, Slot, SourceEntry, SourceId,
    Sources,
};
use crate::clock::Timer;
use crate::cursor::{Cursor, CursorStats};
use crate::trace::DecoderUse;
pub(crate) use near::Around;
use near::Paces;

mod near;

// ----------------------------------------------------------------------------------------
// Frame leases
// ----------------------------------------------------------------------------------------

#[derive(Debug)]
struct Cell {
    frame: Option<VideoFrame>,
    /// Ledger reservation that paid for this surface, even after its session closes.
    owner: u64,
    key: Option<PictureKey>,
}

/// A decoded frame shared by the slots that show it, the cursor that decoded it and the GPU
/// submissions drawing it. Cloning shares it. Its cell goes back to the [`FramePool`] when the
/// last lease is dropped, and the pool releases the frame (and the decoder surface behind it)
/// on its own thread, so dropping a lease never closes a surface on the present thread.
#[derive(Debug, Clone)]
pub struct FrameLease(Arc<Cell>);

impl FrameLease {
    pub fn frame(&self) -> &VideoFrame {
        self.0
            .frame
            .as_ref()
            .expect("a lease holds its frame until the pool takes the cell back")
    }

    /// Whether two leases share one cell.
    pub fn same(&self, other: &FrameLease) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Reference-counted cells for decoded frames, reused once no lease holds them, so steady
/// playback allocates no lease. Cells beyond `capacity` are allocated and dropped as needed
/// (counted in [`FramePool::overflow`]).
#[derive(Debug)]
pub struct FramePool {
    cells: Vec<Arc<Cell>>,
    capacity: usize,
    overflow: u64,
}

impl FramePool {
    pub fn new(capacity: usize) -> FramePool {
        FramePool {
            cells: Vec::with_capacity(capacity),
            capacity,
            overflow: 0,
        }
    }

    /// Moves `frame` into a free cell. Frames left in cells no lease holds anymore are
    /// released first.
    pub fn lease(&mut self, frame: VideoFrame) -> FrameLease {
        self.lease_for(frame, 0, None)
    }

    /// Two different buffers at the same PTS can be visible together after a seek or
    /// through independent cursors. Give them distinct keys until the old leases expire.
    fn picture(
        &mut self,
        frame: VideoFrame,
        source: SourceId,
        owner: u64,
    ) -> (FrameLease, PictureKey) {
        let mut key = PictureKey {
            source,
            pts: frame.pts,
            serial: 0,
        };
        for cell in &self.cells {
            if let (Some(k), Some(f)) = (cell.key, &cell.frame)
                && k.source == source
                && k.pts == frame.pts
            {
                let same = match (&f.data, &frame.data) {
                    (FrameData::Cpu(x), FrameData::Cpu(y)) => Arc::ptr_eq(x, y),
                    (FrameData::Gpu(x), FrameData::Gpu(y)) => Arc::ptr_eq(x, y),
                    _ => false,
                };
                if same {
                    return (FrameLease(Arc::clone(cell)), k);
                }
                key.serial = key.serial.max(k.serial.saturating_add(1));
            }
        }
        (self.lease_for(frame, owner, Some(key)), key)
    }

    fn lease_for(&mut self, frame: VideoFrame, owner: u64, key: Option<PictureKey>) -> FrameLease {
        let mut free = None;
        for (i, cell) in self.cells.iter_mut().enumerate() {
            if let Some(c) = Arc::get_mut(cell) {
                c.frame = None;
                free.get_or_insert(i);
            }
        }
        if let Some(i) = free {
            if let Some(c) = Arc::get_mut(&mut self.cells[i]) {
                c.frame = Some(frame);
                c.owner = owner;
                c.key = key;
            }
            return FrameLease(Arc::clone(&self.cells[i]));
        }
        let cell = Arc::new(Cell {
            frame: Some(frame),
            owner,
            key,
        });
        if self.cells.len() < self.capacity {
            self.cells.push(Arc::clone(&cell));
        } else {
            self.overflow += 1;
        }
        FrameLease(cell)
    }

    /// Releases the frames of cells no lease holds (pause, hide, clear).
    pub fn sweep(&mut self) {
        for cell in &mut self.cells {
            if let Some(c) = Arc::get_mut(cell) {
                c.frame = None;
            }
        }
    }

    /// Cells some lease holds.
    pub fn leased(&self) -> usize {
        self.cells
            .iter()
            .filter(|c| Arc::strong_count(c) > 1)
            .count()
    }

    fn leased_by(&self, owner: u64) -> usize {
        self.cells
            .iter()
            .filter(|c| c.owner == owner && Arc::strong_count(c) > 1)
            .count()
    }

    /// Frames that held a decoded frame without a lease (not yet swept).
    pub fn retained(&self) -> usize {
        self.cells
            .iter()
            .filter(|c| Arc::strong_count(c) == 1 && c.frame.is_some())
            .count()
    }

    /// Leases made beyond the pool's capacity.
    pub fn overflow(&self) -> u64 {
        self.overflow
    }
}

// ----------------------------------------------------------------------------------------
// Run cursors
// ----------------------------------------------------------------------------------------

/// A decoder session positioned for one run: the engine's [`Cursor`] (the frame at or before a
/// time, decoding forward, seeking only on jumps) plus the picture it last gave as a lease, so
/// a repeated picture is shared instead of copied.
pub struct RunCursor {
    cursor: Cursor,
    source: SourceId,
    held: Option<(FrameLease, PictureKey)>,
    /// The keyframe decoded alone last, and the time it was asked for by.
    key: Option<(Time, FrameLease, PictureKey)>,
    /// Keyframes alone don't work with this file.
    no_keyframes: bool,
    /// The size of its pictures, once some were decoded. Another file it is switched to has
    /// the same format.
    size: Option<(u32, u32)>,
    /// How long one of its pictures shows on average, as far as that is known.
    interval: Option<Time>,
    /// The last decoding was cancelled on the way: the next goes on from somewhere in between.
    cut_short: bool,
    /// Seeks and frames returned since the session opened, from the cursor's stats.
    seeks: u32,
    decoded: u32,
}

impl fmt::Debug for RunCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunCursor")
            .field("cursor", &self.cursor)
            .field("source", &self.source)
            .finish()
    }
}

impl RunCursor {
    pub(crate) fn new(cursor: Cursor, source: SourceId) -> RunCursor {
        RunCursor {
            cursor,
            source,
            held: None,
            key: None,
            no_keyframes: false,
            size: None,
            interval: None,
            cut_short: false,
            seeks: 0,
            decoded: 0,
        }
    }

    /// The cursor's answer at `t`, with what it took; the work is added to this run's totals.
    /// `passed` gets the frames gone past on the way.
    fn frame_at(
        &mut self,
        t: Time,
        control: &DecodeControl,
        passed: &mut dyn FnMut(VideoFrame, Time, &Arc<VideoSessionInfo>),
    ) -> (Result<Option<VideoFrame>, MediaError>, CursorStats) {
        let read_to = self.cursor.ahead(t).and(self.cursor.read_to());
        let result = self.cursor.frame_at_with(t, control, passed);
        let stats = self.take_stats();
        let resumed = std::mem::replace(&mut self.cut_short, result.is_err());
        if let Ok(Some(frame)) = &result {
            self.size = Some((frame.width, frame.height));
            if !resumed && let Some(interval) = self.average(read_to, frame.pts, stats.frames) {
                self.interval = Some(interval);
            }
            self.interval = self.interval.or(self.cursor.interval());
        }
        (result, stats)
    }

    /// How long a picture shows on average, of the `frames` just decoded: those after `read_to`,
    /// or without it those from the keyframe before `pts` on. The last one alone may show for
    /// seconds in a screen recording.
    fn average(&self, read_to: Option<Time>, pts: Time, frames: u32) -> Option<Time> {
        let (from, frames) = match read_to {
            Some(read_to) => (read_to, frames),
            None => {
                let keyframe = self.cursor.keyframes_around(pts)?.before?;
                (keyframe, frames.checked_sub(1)?)
            }
        };
        let time = self.cursor.read_to()?.checked_sub(from).ok()?;
        let each = Rational::try_new(1, frames.into()).ok()?;
        time.checked_scale(each).ok().filter(|t| *t > Time::ZERO)
    }

    fn take_stats(&mut self) -> CursorStats {
        let stats = self.cursor.take_stats();
        self.seeks = self.seeks.saturating_add(stats.seeks);
        self.decoded = self.decoded.saturating_add(stats.returned);
        stats
    }

    pub fn source(&self) -> SourceId {
        self.source
    }

    pub fn path(&self) -> &Path {
        &self.cursor.path
    }

    /// The decode path for traces, such as `hw:d3d11va`.
    pub fn label(&self) -> &Arc<str> {
        &self.cursor.label
    }

    /// How the session decodes, for reports.
    pub fn info(&self) -> &Arc<VideoSessionInfo> {
        self.cursor.info()
    }

    /// The presentation time of the picture after the last one given: `None` when that was the
    /// last of the stream, or the next can't be read. Export compares it with the picture's
    /// length to find pictures that are missing.
    pub fn next_pts(&self) -> Option<Time> {
        self.cursor.next_pts()
    }

    /// Seeks since the session opened.
    pub fn seeks(&self) -> u32 {
        self.seeks
    }

    /// Frames the session returned since it opened.
    pub fn decoded(&self) -> u32 {
        self.decoded
    }

    /// The picture showing at media time `wanted`, as a lease: the one held when it is still
    /// that picture, otherwise the newly decoded frame moved into a pooled cell. Cancelled, it
    /// keeps what it decoded and goes on from there when asked again. The frames decoded go
    /// into the history, as far as `share` has room for them.
    fn picture(
        &mut self,
        wanted: Time,
        frames: &mut FramePool,
        history: &mut History,
        share: Share,
        control: &DecodeControl,
        report: &mut SlotReport,
    ) -> Result<Option<(FrameLease, PictureKey)>, PictureError> {
        // A held bracket needs neither a pull nor a VideoFrame clone. Drop the cursor's
        // reference before counting the surfaces that would survive advancing it.
        if let Some((lease, key)) = &self.held
            && self.cursor.still_shows(wanted)
        {
            return Ok(Some((lease.clone(), *key)));
        }
        self.forget();
        share.make_room(0, frames, history);
        frames.sweep();
        if frames.leased_by(share.owner) + 2 > usize::from(share.held) {
            return Err(PictureError::Full);
        }
        let source = self.source;
        let (answer, stats) = self.frame_at(wanted, control, &mut |frame, until, how| {
            if !frame.is_gpu() {
                history.keep(source, &frame, Some(until), how);
            } else if history.is_on() && share.make_room(1, frames, history) {
                let (lease, _) = frames.picture(frame, source, share.owner);
                history.keep_surface(source, lease, share.owner, Some(until), how);
            }
        });
        report.add(stats);
        let frame = match answer {
            Ok(Some(frame)) => frame,
            Ok(None) => return Ok(None),
            Err(e) if e.is_cancelled() => return Err(PictureError::Cancelled),
            Err(e) => return Err(PictureError::Decode(e)),
        };
        // The decoder knows the frame after it by now, or that there is none.
        let until = self.cursor.shows_until();
        if !frame.is_gpu() {
            history.keep(source, &frame, until, self.cursor.info());
        }
        let (lease, key) = frames.picture(frame, source, share.owner);
        if lease.frame().is_gpu() && share.make_room(0, frames, history) {
            history.keep_surface(
                source,
                lease.clone(),
                share.owner,
                until,
                self.cursor.info(),
            );
        }
        self.held = Some((lease.clone(), key));
        Ok(Some((lease, key)))
    }

    fn switch(&mut self, path: &Path, stream: u32, source: SourceId) -> Result<bool, MediaError> {
        if !self.cursor.switch(path, stream)? {
            return Ok(false);
        }
        self.source = source;
        self.no_keyframes = false;
        self.interval = None;
        self.forget();
        Ok(true)
    }

    /// Lets go of the pictures it holds.
    fn forget(&mut self) {
        self.held = None;
        self.key = None;
    }
}

/// The surfaces a session reserved, for its queue, the cursor and what the GPU still draws
/// first; the history gets what those leave over.
#[derive(Clone, Copy)]
struct Share {
    owner: u64,
    held: u16,
    /// Of `held`, what is needed besides the queue.
    overhead: u16,
}

impl Share {
    /// Lets go of pictures in the history until `more` surfaces fit beside the ones leased.
    /// Returns whether they do.
    fn make_room(&self, more: usize, frames: &FramePool, history: &mut History) -> bool {
        loop {
            let used = frames.leased_by(self.owner) + more + usize::from(self.overhead);
            if used <= usize::from(self.held) {
                return true;
            }
            if !history.drop_surface(self.owner) {
                return false;
            }
        }
    }
}

enum PictureError {
    Full,
    Cancelled,
    Decode(MediaError),
}

/// What decoding one slot took, for traces: the work of all its requests, and the details of
/// the first one (the top layer's).
#[derive(Debug, Clone, Default)]
pub(crate) struct SlotReport {
    /// Frames, preroll included, packets and seeks of every request.
    pub stats: CursorStats,
    /// The most expensive way any request found its decoder.
    pub decoder: DecoderUse,
    /// The first request's wanted time, and the picture's with the one after it: the bracket
    /// that proves the answer.
    pub target: Option<Time>,
    pub pts: Option<Time>,
    pub next_pts: Option<Time>,
    /// Every picture decoded is the one showing at its wanted time.
    pub exact: Option<bool>,
    /// The first request's decode path.
    pub label: Option<Arc<str>>,
    /// The time of the picture standing in for the first request's.
    pub near: Option<Time>,
}

impl SlotReport {
    fn add(&mut self, s: CursorStats) {
        self.stats.returned = self.stats.returned.saturating_add(s.returned);
        self.stats.frames = self.stats.frames.saturating_add(s.frames);
        self.stats.packets = self.stats.packets.saturating_add(s.packets);
        self.stats.seeks = self.stats.seeks.saturating_add(s.seeks);
    }

    fn found(&mut self, decoder: DecoderUse) {
        let cost = |d: DecoderUse| match d {
            DecoderUse::None => 0,
            DecoderUse::Reused => 1,
            DecoderUse::Prepared => 2,
            DecoderUse::Switched => 3,
            DecoderUse::Opened => 4,
        };
        if cost(decoder) > cost(self.decoder) {
            self.decoder = decoder;
        }
    }

    fn bracket(&mut self, first: bool, target: Time, pts: Time, next_pts: Option<Time>) {
        let exact = pts <= target && next_pts.is_none_or(|n| n > target);
        self.exact = Some(self.exact.unwrap_or(true) && exact);
        if first {
            self.target = Some(target);
            self.pts = Some(pts);
            self.next_pts = next_pts;
        }
    }
}

// ----------------------------------------------------------------------------------------
// The ledger
// ----------------------------------------------------------------------------------------

/// A run on a source: what a session is positioned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RunKey {
    pub run: RunId,
    pub source: SourceId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Decoding for a run of the current frames.
    Active,
    /// With the opener thread.
    Opening,
    /// Opened ahead of its run's first frame and positioned there.
    Ready,
    /// Not needed now: reused for its run, switched to another file or evicted.
    Idle,
}

#[derive(Debug)]
struct Session {
    state: State,
    key: RunKey,
    /// `None` only while opening.
    cursor: Option<RunCursor>,
    /// Surfaces charged until the session closes.
    held: u16,
    last_use: u64,
    /// The full ticket while opening. Its serial is unique even across replacement pools.
    ticket: Option<OpenTicket>,
    /// Fixed surface reservation, preserved when a decoder switches files.
    owner: u64,
    /// Frame index the run first shows at, for prepared sessions.
    deadline: i64,
    /// Opening for a timeline that no longer wants it: closed when the reply comes.
    retired: bool,
}

/// A speculative open, tagged so its reply can be told apart from stale ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenTicket {
    pub program: ProgramId,
    pub epoch: u64,
    pub run: RunId,
    pub source: SourceId,
    serial: u64,
    generation: u64,
}

/// Work for the opener thread: switch the idle session handed over (when it can take the
/// file) or open one, then seek to `at` and decode the frame there and the next. Run it with
/// [`open_run`].
#[derive(Debug)]
pub struct OpenJob {
    pub ticket: OpenTicket,
    pub path: PathBuf,
    pub stream: u32,
    /// Media time of the run's first contributing frame.
    pub at: Time,
    pub prefs: DecodePreferences,
    reuse: Option<RunCursor>,
    control: DecodeControl,
}

impl OpenJob {
    /// Stops the job once `control` is cancelled, instead of when the pool starts another
    /// epoch: for an engine whose control calls advance a counter before the decode thread
    /// hears of them.
    pub fn cancelled_by(mut self, control: DecodeControl) -> OpenJob {
        self.control = control;
        self
    }
}

/// The opener's answer, for [`CursorPool::accept`].
#[derive(Debug)]
pub struct OpenReply {
    pub ticket: OpenTicket,
    result: Result<RunCursor, MediaError>,
    /// The session of a cancelled job, when it had one: opening is the expensive part, so the
    /// pool takes it back.
    unused: Option<RunCursor>,
}

/// What [`CursorPool::accept`] made of a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accepted {
    /// The run is prepared.
    Ready,
    /// For another program or epoch, or for a session no longer in the ledger: not taken as
    /// prepared. A session that came back is kept as idle (it may still serve its run after
    /// a seek) or closed.
    Stale,
    /// The open failed; the run is retried once more this epoch.
    Failed(String),
}

/// Why a run gave no picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError {
    /// Its session is with the opener thread: wait for the reply, [`CursorPool::accept`] it
    /// and ask again.
    Opening(RunId),
    /// More live runs than the ledger allows, even with the shortest queue. The engine
    /// reports overload and offers a cached range or a lighter proxy.
    Overload { live: u16 },
    /// Pictures decoded before, and not let go of yet, hold the surfaces its decoder needs. Not
    /// a failure: ask again once some were.
    Crowded,
    /// The run failed twice this epoch.
    Failed {
        clip: ClipId,
        time: Time,
        error: Arc<str>,
    },
    /// The source has no frame there.
    NoFrame,
    /// Its [`DecodeControl`] was cancelled. Not a failure: the session stays, with what it
    /// decoded, and asking again goes on from there.
    Cancelled,
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::Opening(run) => write!(f, "{run} is still opening"),
            RunError::Overload { live } => {
                write!(
                    f,
                    "{live} layers need more decoders than this machine allows now"
                )
            }
            RunError::Crowded => {
                f.write_str("the pictures still in use leave no room for another decoder")
            }
            RunError::Failed { clip, time, error } => {
                write!(f, "{clip} at {time}: {error}")
            }
            RunError::NoFrame => f.write_str("no frame"),
            RunError::Cancelled => f.write_str("cancelled"),
        }
    }
}

/// What the pool has done, for traces and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Sessions opened on the calling thread (the opener's are not counted here).
    pub opens: u32,
    /// Idle sessions switched to another file.
    pub switches: u32,
    pub evictions: u32,
    pub stale_replies: u32,
    pub failures: u32,
}

/// Queue length in frames for `ahead` at `rate`: `ceil(ahead × rate)`, in exact time.
pub fn wanted_frames(ahead: Duration, rate: FrameRate) -> u16 {
    let rate = rate.as_rational();
    let numerator = ahead.as_nanos().saturating_mul(rate.num() as u128);
    let denominator = 1_000_000_000 * rate.den() as u128;
    u16::try_from(numerator.div_ceil(denominator)).unwrap_or(u16::MAX)
}

/// Decoder sessions for runs, in one ledger. Owned by the decode thread (or export's render
/// thread); the opener thread only ever holds a session the pool handed it in an [`OpenJob`].
///
/// Per frame: [`CursorPool::reserve`] the slot's runs, then [`CursorPool::picture`] each
/// request ([`decode_slot`] does both). A run that stops contributing gives its session back
/// as idle: its run may come back, another file may switch to it, or it is evicted first when
/// the ledger is full.
#[derive(Debug)]
pub struct CursorPool {
    limits: CompositionLimits,
    /// `ceil(ahead × rate)`.
    wanted: u16,
    /// The queue the current overlap allows.
    queue: u16,
    /// Most runs live at once this epoch (or announced by [`CursorPool::expect`]).
    peak: u16,
    prefs: DecodePreferences,
    sessions: Vec<Session>,
    /// Failures this epoch, by run: (key, epoch, count, last error).
    strikes: Vec<(RunKey, u64, u8, Arc<str>)>,
    live: Vec<RunKey>,
    program: ProgramId,
    epoch: u64,
    tick: u64,
    generation: Arc<AtomicU64>,
    next_owner: u64,
    frames: FramePool,
    history: History,
    paces: Paces,
    /// What decoding is timed by.
    timer: Timer,
    stats: PoolStats,
}

impl CursorPool {
    /// A pool within `limits`, sizing queues for `wanted` frames ([`wanted_frames`]) and
    /// opening sessions with `prefs` (hardware, threads, device; `frames_held` is set per run).
    pub fn new(limits: CompositionLimits, wanted: u16, prefs: DecodePreferences) -> CursorPool {
        let cells = usize::from(limits.max_extra_surfaces) + 2 * usize::from(limits.max_sessions);
        CursorPool {
            limits,
            wanted,
            queue: limits
                .queue_depth(1, wanted)
                .unwrap_or(limits.min_queue_frames),
            peak: 0,
            prefs,
            sessions: Vec::with_capacity(usize::from(limits.max_sessions) + 1),
            strikes: Vec::new(),
            live: Vec::with_capacity(usize::from(limits.max_sessions)),
            program: ProgramId::default(),
            epoch: 0,
            tick: 0,
            generation: Arc::new(AtomicU64::new(0)),
            next_owner: 1,
            frames: FramePool::new(cells),
            history: History::default(),
            paces: Paces::default(),
            timer: Timer::default(),
            stats: PoolStats::default(),
        }
    }

    /// Times decoding by `timer`.
    pub(crate) fn time_by(&mut self, timer: Timer) {
        self.timer = timer;
    }

    /// New ceilings (a profile or pressure change), applied now to idle and prepared sessions
    /// and at the next open to the rest.
    pub fn set_limits(&mut self, limits: CompositionLimits) {
        self.limits = limits;
        let capacity =
            usize::from(limits.max_extra_surfaces) + 2 * usize::from(limits.max_sessions);
        if self.frames.capacity < capacity {
            self.frames
                .cells
                .reserve(capacity - self.frames.cells.len());
            self.frames.capacity = capacity;
        }
        self.trim();
        self.resize_queue();
    }

    /// Keeps decoded pictures to show again, up to `bytes` of them in memory and, on the GPU,
    /// as many as the reservations of their decoders leave over. A new pool keeps none; 0 lets
    /// go of all.
    pub fn set_history(&mut self, bytes: u64) {
        self.history.set_budget(bytes);
        self.frames.sweep();
    }

    /// The pictures kept to show again.
    pub fn kept_pictures(&self) -> usize {
        self.history.len()
    }

    /// Lets go of the kept pictures of the sources `keep` rejects.
    pub fn retain_pictures(&mut self, keep: impl Fn(SourceId) -> bool) {
        self.history.retain(keep);
        self.frames.sweep();
    }

    /// Another queue length ([`wanted_frames`]): another frame rate. Sessions keep the surfaces
    /// they were opened with.
    pub fn set_wanted(&mut self, wanted: u16) {
        self.wanted = wanted;
        self.resize_queue();
    }

    /// With another device or decode path no session may return old surfaces, including
    /// an active cursor and a job still on the opener. Invalidate Sources at the same time.
    pub fn set_prefs(&mut self, prefs: DecodePreferences) {
        let same_device = match (&self.prefs.device, &prefs.device) {
            (None, None) => true,
            (Some(a), Some(b)) => std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b)),
            _ => false,
        };
        if !same_device
            || self.prefs.hardware != prefs.hardware
            || self.prefs.keep_on_gpu != prefs.keep_on_gpu
        {
            self.clear();
            self.strikes.clear();
            self.paces.clear();
        }
        self.prefs = prefs;
    }

    /// Starts a new epoch (play, seek, rate change) or program. Pending opens become stale,
    /// prepared sessions idle (they were prepared for the old position), every session idle
    /// until a slot reserves it again, and failures are forgotten.
    pub fn begin(&mut self, program: ProgramId, epoch: u64) {
        if self.program != program || self.epoch != epoch {
            self.generation.fetch_add(1, Ordering::Release);
            self.strikes.clear();
        }
        self.program = program;
        self.epoch = epoch;
        self.peak = 0;
        self.live.clear();
        for s in &mut self.sessions {
            if matches!(s.state, State::Active | State::Ready) {
                s.state = State::Idle;
            }
        }
        self.trim();
        self.resize_queue();
    }

    /// Goes on with `program`, an edit that keeps playing: sessions, pending opens, failures
    /// and the epoch stay as they are, so a decoder prepared (or being prepared) for a cut
    /// the edit didn't touch still serves it. Close what the new program doesn't use with
    /// [`CursorPool::retain`].
    pub fn rebase(&mut self, program: ProgramId) {
        self.program = program;
    }

    /// Announces the most runs live at once ahead (from the [`super::Horizon`]), so the queue
    /// is sized for the overlap before sessions open. Returns the queue depth, or
    /// [`RunError::Overload`].
    pub fn expect(&mut self, runs: u16) -> Result<u16, RunError> {
        // An impossible frame must not poison the rest of the epoch.
        if self.limits.queue_depth(runs, self.wanted).is_none() {
            return Err(RunError::Overload { live: runs });
        }
        self.peak = self.peak.max(runs);
        self.resize_queue();
        self.queue_for(self.peak)
            .ok_or(RunError::Overload { live: self.peak })
    }

    /// Reserves the runs `slot` needs before any session is chosen for them: they are live,
    /// never switched or evicted. Active sessions of runs the slot doesn't need have passed
    /// their last use: they become idle and let go of their picture. Returns the queue depth
    /// for the overlap, or [`RunError::Overload`].
    pub fn reserve(&mut self, slot: &Slot) -> Result<u16, RunError> {
        self.live.clear();
        for r in &slot.requests {
            if let Some(source) = r.source {
                let key = RunKey { run: r.run, source };
                if !self.live.contains(&key) {
                    self.live.push(key);
                }
            }
        }
        for s in &mut self.sessions {
            let replaced = self
                .live
                .iter()
                .any(|key| key.run == s.key.run && *key != s.key);
            if replaced && s.state == State::Opening {
                s.retired = true;
            }
            if (s.state == State::Active && !self.live.contains(&s.key))
                || (replaced && s.state == State::Ready)
            {
                s.state = State::Idle;
                if let Some(c) = &mut s.cursor {
                    c.forget();
                }
            }
        }
        self.trim();
        let live = self.live.len() as u16;
        if self.limits.queue_depth(live, self.wanted).is_some() {
            self.peak = self.peak.max(live);
        }
        self.resize_queue();
        // Gaps, generators and pure dip colors need no decoder, even while the previous
        // shot's surfaces drain after a pressure change.
        if live == 0 {
            return Ok(self.queue);
        }
        self.queue_for(live)
            .map(|_| self.queue)
            .ok_or(RunError::Overload { live })
    }

    /// Gives the session of `run` back as idle (its last use), letting go of its picture.
    pub fn release(&mut self, run: RunId) {
        self.live.retain(|r| r.run != run);
        for s in &mut self.sessions {
            if s.key.run == run && s.state == State::Opening {
                s.retired = true;
            }
            if s.key.run == run && matches!(s.state, State::Active | State::Ready) {
                s.state = State::Idle;
                if let Some(c) = &mut s.cursor {
                    c.forget();
                }
            }
        }
        self.trim();
    }

    /// The picture for `request` from its run's session, opening or switching one if needed.
    /// A decode error closes the session and opens a fresh one at the same time, once; a
    /// second error marks the run failed until the next epoch.
    pub fn picture(
        &mut self,
        request: &Request,
        source: &SourceEntry,
        providers: &ProviderRegistry,
    ) -> Result<Picture, RunError> {
        let mut report = SlotReport::default();
        self.picture_with(
            request,
            source,
            providers,
            &DecodeControl::none(),
            true,
            &mut report,
        )
    }

    /// [`CursorPool::picture`] that stops with [`RunError::Cancelled`] once `control` is
    /// cancelled, and adds what it did to `report` (`first`: this is the slot's first request).
    pub(crate) fn picture_with(
        &mut self,
        request: &Request,
        source: &SourceEntry,
        providers: &ProviderRegistry,
        control: &DecodeControl,
        first: bool,
        report: &mut SlotReport,
    ) -> Result<Picture, RunError> {
        let key = RunKey {
            run: request.run,
            source: source.id,
        };
        self.tick += 1;
        if let Some(picture) = self.kept(request, source, first, report) {
            return Ok(picture);
        }
        loop {
            if let Some(error) = self.failed(key) {
                return Err(RunError::Failed {
                    clip: request.clip,
                    time: request.source_time,
                    error,
                });
            }
            // Opening is a long call that can't stop half way: not for work nobody wants.
            if control.is_cancelled() {
                return Err(RunError::Cancelled);
            }
            let i = match self.session_for(key, source, providers) {
                Ok((i, decoder)) => {
                    report.found(decoder);
                    i
                }
                Err(Opened::Busy(e)) => return Err(e),
                Err(Opened::Error(e)) => {
                    self.strike(key, &e, 1);
                    continue;
                }
            };
            let tick = self.tick;
            let overhead = self.limits.held_per_run(0);
            let started = self.timer.now();
            let Self {
                sessions,
                frames,
                history,
                paces,
                ..
            } = self;
            let s = &mut sessions[i];
            s.state = State::Active;
            s.last_use = tick;
            let Some(cursor) = s.cursor.as_mut() else {
                return Err(RunError::Opening(key.run));
            };
            let share = Share {
                owner: s.owner,
                held: s.held,
                overhead,
            };
            let before = report.stats.frames;
            let answer =
                cursor.picture(request.wanted_pts, frames, history, share, control, report);
            let decoded = report.stats.frames - before;
            let took = self.timer.now().saturating_duration_since(started);
            paces.note(cursor, decoded, took);
            if first {
                // After decoding: a fallback to software renames the path.
                report.label = Some(Arc::clone(cursor.label()));
            }
            match answer {
                Ok(Some((frame, key))) => {
                    report.bracket(first, request.wanted_pts, key.pts, cursor.next_pts());
                    return Ok(Picture {
                        key,
                        actual_pts: key.pts,
                        frame,
                        rotation: source.resolved.rotation,
                        pixel_aspect: source.resolved.pixel_aspect,
                        decoded: Arc::clone(cursor.info()),
                    });
                }
                Ok(None) => return Err(RunError::NoFrame),
                Err(PictureError::Cancelled) => return Err(RunError::Cancelled),
                Err(PictureError::Full) => {
                    return Err(RunError::Overload {
                        live: self.live.len() as u16,
                    });
                }
                Err(PictureError::Decode(e)) => {
                    self.close(i);
                    self.strike(key, &e.to_string(), 1);
                }
            }
        }
    }

    /// Prepares `run`'s session ahead of its first contributing frame `deadline`, positioned at
    /// media time `at` (handles included): a job for the opener thread, or `None` when the run
    /// already has a session or a pending open, failed this epoch, or the ledger has no room
    /// without evicting a prepared or live session (speculative opens wait).
    pub fn prepare(
        &mut self,
        run: RunId,
        source: &SourceEntry,
        at: Time,
        deadline: i64,
    ) -> Option<OpenJob> {
        let key = RunKey {
            run,
            source: source.id,
        };
        if self.failed(key).is_some()
            || self.live.contains(&key)
            || self.over_limits(0)
            || self
                .live
                .iter()
                .any(|k| !self.sessions.iter().any(|s| s.key == *k))
        {
            return None;
        }
        let own = self.sessions.iter().position(|s| s.key == key);
        if let Some(i) = own
            && self.sessions[i].state != State::Idle
        {
            return None;
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let ticket = OpenTicket {
            program: self.program,
            epoch: self.epoch,
            run,
            source: source.id,
            serial: NEXT.fetch_add(1, Ordering::Relaxed),
            generation: self.generation.load(Ordering::Relaxed),
        };
        // Cheapest first: the run's own idle session (positioned again), an idle session
        // already on the file, then any idle one to switch (no new decoder or surfaces), then
        // a new session if the ledger has room.
        if let Some(i) = own
            && !self.usable_idle(&self.sessions[i])
        {
            self.evict(i);
        }
        let reuse = self
            .sessions
            .iter()
            .position(|s| s.key == key)
            .or_else(|| self.idle_on(key.source))
            .or_else(|| self.oldest_idle(|s| self.usable_idle(s)));
        let held = match reuse {
            Some(i) => {
                let s = &mut self.sessions[i];
                s.state = State::Opening;
                s.key = key;
                s.ticket = Some(ticket);
                s.deadline = deadline;
                s.retired = false;
                s.held
            }
            None => {
                let held = self.room(false).ok()?;
                let owner = self.next_owner;
                self.next_owner += 1;
                self.sessions.push(Session {
                    state: State::Opening,
                    key,
                    cursor: None,
                    held,
                    last_use: self.tick,
                    ticket: Some(ticket),
                    owner,
                    deadline,
                    retired: false,
                });
                held
            }
        };
        let reuse = reuse.and_then(|i| self.sessions[i].cursor.take());
        Some(OpenJob {
            ticket,
            control: DecodeControl::current(&self.generation),
            path: source.resolved.path.clone(),
            stream: source.resolved.stream,
            at,
            prefs: DecodePreferences {
                frames_held: held,
                ..self.prefs.clone()
            },
            reuse,
        })
    }

    /// Takes the opener's reply. Only a reply for this epoch (and for the program it was made
    /// for, or one [rebased](CursorPool::rebase) on it), for a session still opening under its
    /// ticket, prepares the run. The session of a stale or cancelled one comes back idle (it
    /// may still serve its run after a seek, or another file) or is closed.
    pub fn accept(&mut self, reply: OpenReply) -> Accepted {
        let OpenReply {
            ticket,
            result,
            unused,
        } = reply;
        let Some(i) = self
            .sessions
            .iter()
            .position(|s| s.state == State::Opening && s.ticket == Some(ticket))
        else {
            self.stats.stale_replies += 1;
            return Accepted::Stale;
        };
        let cancelled = result.as_ref().is_err_and(|e| e.is_cancelled());
        if self.sessions[i].retired
            || (cancelled && unused.is_none())
            || (self.over_limits(0) && !self.live.contains(&self.sessions[i].key))
        {
            self.sessions.swap_remove(i);
            self.stats.stale_replies += 1;
            return Accepted::Stale;
        }
        if cancelled && let Some(cursor) = unused {
            let s = &mut self.sessions[i];
            // It may not have been switched to the job's file yet.
            s.key.source = cursor.source();
            s.ticket = None;
            s.cursor = Some(cursor);
            s.state = State::Idle;
            s.last_use = 0;
            self.stats.stale_replies += 1;
            return Accepted::Stale;
        }
        // The generation moves with every new epoch or program, but not with a rebase.
        let current = ticket.epoch == self.epoch
            && ticket.generation == self.generation.load(Ordering::Relaxed);
        match result {
            Ok(cursor) => {
                let s = &mut self.sessions[i];
                s.ticket = None;
                s.cursor = Some(cursor);
                if current {
                    s.state = State::Ready;
                    Accepted::Ready
                } else {
                    s.state = State::Idle;
                    s.last_use = 0;
                    self.stats.stale_replies += 1;
                    Accepted::Stale
                }
            }
            Err(e) => {
                let key = self.sessions[i].key;
                self.close(i);
                if current {
                    let e = e.to_string();
                    self.strike(key, &e, 1);
                    Accepted::Failed(e)
                } else {
                    self.stats.stale_replies += 1;
                    Accepted::Stale
                }
            }
        }
    }

    /// Releases frames no slot or GPU submission holds anymore, and idle sessions' pictures
    /// (pause, hide).
    pub fn sweep(&mut self) {
        for s in &mut self.sessions {
            if s.state == State::Idle
                && let Some(c) = &mut s.cursor
            {
                c.forget();
            }
        }
        self.frames.sweep();
    }

    /// Closes every session (no timeline, or shutdown). Pending opens are closed when their
    /// replies come.
    pub fn clear(&mut self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.live.clear();
        self.history.clear();
        self.retain(|_| false);
    }

    /// Closes every decoder the pool has, live runs' too, for a frame whose pictures can't all
    /// have one at once: pictures decoded already stay, and the runs still to decode open
    /// theirs again in the room that gives. Returns whether there were any.
    pub(crate) fn close_decoders(&mut self) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| s.state == State::Opening);
        self.stats.evictions += (before - self.sessions.len()) as u32;
        self.forget_closed();
        self.frames.sweep();
        self.sessions.len() < before
    }

    /// Closes idle and prepared sessions whose run and source `keep` rejects, and marks
    /// pending opens it rejects to be closed when their replies come: for a new timeline, keep
    /// the runs it still has on the sources they still resolve to. Sessions of live runs stay.
    pub fn retain(&mut self, keep: impl Fn(RunKey) -> bool) {
        let live = &self.live;
        let before = self.sessions.len();
        self.sessions.retain_mut(|s| match s.state {
            State::Opening => {
                if !keep(s.key) {
                    s.retired = true;
                }
                true
            }
            State::Active | State::Ready | State::Idle => live.contains(&s.key) || keep(s.key),
        });
        self.stats.evictions += (before - self.sessions.len()) as u32;
        self.forget_closed();
        self.frames.sweep();
    }

    /// Forgets pending opens whose replies will never come (the opener thread is gone), so
    /// their runs open here instead.
    pub fn abandon_opens(&mut self) {
        self.sessions.retain(|s| s.state != State::Opening);
        self.forget_closed();
    }

    /// The sources of the sessions in the ledger, one per session (for a session being opened,
    /// the source it opens).
    pub fn session_sources(&self) -> impl Iterator<Item = SourceId> + '_ {
        self.sessions.iter().map(|s| s.key.source)
    }

    /// The queue depth the current overlap allows: report it to the at-risk monitor.
    pub fn queue_depth(&self) -> u16 {
        self.queue
    }

    /// Sessions in the ledger: active, opening, ready and idle.
    pub fn sessions(&self) -> usize {
        self.sessions.len()
    }

    /// Fixed pools plus distinct surfaces still leased after their session closed.
    pub fn held_surfaces(&self) -> u32 {
        let reserved: u32 = self.sessions.iter().map(|s| u32::from(s.held)).sum();
        reserved + self.orphans()
    }

    fn orphans(&self) -> u32 {
        self.frames
            .cells
            .iter()
            .filter(|c| {
                Arc::strong_count(c) > 1 && !self.sessions.iter().any(|s| s.owner == c.owner)
            })
            .count() as u32
    }

    pub fn limits(&self) -> CompositionLimits {
        self.limits
    }

    pub fn stats(&self) -> PoolStats {
        self.stats
    }

    pub fn frames(&self) -> &FramePool {
        &self.frames
    }

    /// Whether `run` has a prepared session waiting for its first frame.
    pub fn is_ready(&self, run: RunId) -> bool {
        self.sessions
            .iter()
            .any(|s| s.key.run == run && s.state == State::Ready)
    }

    /// Whether `run`'s session is with the opener thread.
    pub fn is_opening(&self, run: RunId) -> bool {
        self.sessions
            .iter()
            .any(|s| s.key.run == run && s.state == State::Opening)
    }

    /// The session decoding for `run`, for traces and tests.
    pub fn cursor(&self, run: RunId) -> Option<&RunCursor> {
        self.sessions
            .iter()
            .filter(|s| s.key.run == run && s.cursor.is_some())
            .max_by_key(|s| {
                (
                    s.state == State::Active,
                    s.state == State::Ready,
                    s.last_use,
                )
            })
            .and_then(|s| s.cursor.as_ref())
    }

    // -- internals ---------------------------------------------------------------------

    /// The picture for `request` from the history: nothing is decoded.
    fn kept(
        &mut self,
        request: &Request,
        source: &SourceEntry,
        first: bool,
        report: &mut SlotReport,
    ) -> Option<Picture> {
        let found = self.history.find(source.id, request.wanted_pts)?;
        // A surface has its lease already. A picture in memory counts for a decoder of its
        // file, like the ones that decoder gives, or as one of a closed decoder.
        let sessions = self.sessions.iter();
        let session = sessions
            .filter(|s| s.key.source == source.id)
            .max_by_key(|s| s.key.run == request.run);
        let owner = session.map_or(0, |s| s.owner);
        if first && let Some(cursor) = session.and_then(|s| s.cursor.as_ref()) {
            report.label = Some(Arc::clone(cursor.label()));
        }
        let (until, decoded) = (found.until, Arc::clone(found.decoded));
        let (frame, key) = self.frames.picture(found.frame.clone(), source.id, owner);
        report.bracket(first, request.wanted_pts, key.pts, until);
        Some(Picture {
            key,
            actual_pts: key.pts,
            frame,
            rotation: source.resolved.rotation,
            pixel_aspect: source.resolved.pixel_aspect,
            decoded,
        })
    }

    /// Closes a session; its decoder's surfaces in the history go with it.
    fn close(&mut self, i: usize) {
        let session = self.sessions.swap_remove(i);
        self.history.drop_owner(session.owner);
    }

    /// Lets go of kept surfaces whose decoder closed.
    fn forget_closed(&mut self) {
        let sessions = &self.sessions;
        self.history
            .retain_owners(|owner| sessions.iter().any(|s| s.owner == owner));
    }

    /// The session for `key`, and how it was found: its own, an idle one already on the source,
    /// an idle one switched to it, or a new one within the ledger.
    ///
    /// The session used last is switched only when there is no room for another: a drag that
    /// crosses a cut comes back over it, and then finds both files open.
    fn session_for(
        &mut self,
        key: RunKey,
        source: &SourceEntry,
        providers: &ProviderRegistry,
    ) -> Result<(usize, DecoderUse), Opened> {
        if let Some(i) = self.sessions.iter().position(|s| s.key == key) {
            return match self.sessions[i].state {
                State::Opening => Err(Opened::Busy(RunError::Opening(key.run))),
                State::Ready => Ok((i, DecoderUse::Prepared)),
                State::Active | State::Idle => Ok((i, DecoderUse::Reused)),
            };
        }
        if let Some(i) = self.idle_on(key.source) {
            self.sessions[i].key = key;
            return Ok((i, DecoderUse::Reused));
        }
        let path = &source.resolved.path;
        let stream = source.resolved.stream;
        let newest = (!self.over_limits(self.limits.held_per_run(self.queue)))
            .then(|| {
                self.sessions
                    .iter()
                    .max_by_key(|s| s.last_use)
                    .map(|s| s.owner)
            })
            .flatten();
        // A switched session keeps its decoder's fixed pool: only one sized for the queue.
        let mut after = None;
        while let Some(j) = self.oldest_idle(|s| {
            Some((s.last_use, s.owner)) > after && Some(s.owner) != newest && self.usable_idle(s)
        }) {
            after = Some((self.sessions[j].last_use, self.sessions[j].owner));
            let switched = match self.sessions[j].cursor.as_mut() {
                Some(c) => c.switch(path, stream, key.source),
                None => Ok(false),
            };
            match switched {
                Ok(true) => {
                    self.sessions[j].key = key;
                    self.stats.switches += 1;
                    return Ok((j, DecoderUse::Switched));
                }
                Ok(false) => {}
                Err(_) => self.evict(j),
            }
        }
        let held = self.room(true).map_err(Opened::Busy)?;
        let prefs = DecodePreferences {
            frames_held: held,
            ..self.prefs.clone()
        };
        let session = providers
            .open_video(path, stream, &prefs)
            .map_err(|e| Opened::Error(e.to_string()))?;
        self.stats.opens += 1;
        let owner = self.next_owner;
        self.next_owner += 1;
        self.sessions.push(Session {
            state: State::Active,
            key,
            cursor: Some(RunCursor::new(
                Cursor::new(path.clone(), session),
                key.source,
            )),
            held,
            last_use: self.tick,
            ticket: None,
            owner,
            deadline: 0,
            retired: false,
        });
        Ok((self.sessions.len() - 1, DecoderUse::Opened))
    }

    /// An idle session on `source` whose run isn't live.
    fn idle_on(&self, source: SourceId) -> Option<usize> {
        self.oldest_idle(|s| s.key.source == source && self.usable_idle(s))
    }

    /// A fixed pool must cover the queue without taking the space reserved for other runs.
    fn usable_idle(&self, s: &Session) -> bool {
        let needed = self.limits.held_per_run(self.queue);
        if s.held < needed
            || self.over_limits(0)
            || self.frames.leased_by(s.owner) + 2 > usize::from(s.held)
        {
            return false;
        }
        let mut available = u32::from(self.limits.max_extra_surfaces)
            .saturating_sub(self.orphans() + u32::from(s.held));
        let mut remaining = self.peak.saturating_sub(1);
        for fixed in self.sessions.iter().filter(|s| self.live.contains(&s.key)) {
            available = available.saturating_sub(u32::from(fixed.held));
            remaining = remaining.saturating_sub(1);
        }
        available >= u32::from(remaining) * u32::from(needed)
    }

    /// Oldest eligible session across the entire ledger, including custom limits.
    fn oldest_idle(&self, eligible: impl Fn(&Session) -> bool) -> Option<usize> {
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.state == State::Idle && !self.live.contains(&s.key) && eligible(s))
            .min_by_key(|(_, s)| (s.last_use, s.owner))
            .map(|(i, _)| i)
    }

    /// A session that may go to make room: the least recently used idle one, then (for a
    /// live need) the prepared one needed last.
    fn evictable(&self, include_ready: bool) -> Option<usize> {
        if let Some(i) = self.oldest_idle(|_| true) {
            return Some(i);
        }
        if !include_ready {
            return None;
        }
        self.sessions
            .iter()
            .enumerate()
            .filter(|(_, s)| s.state == State::Ready && !self.live.contains(&s.key))
            .max_by_key(|(_, s)| s.deadline)
            .map(|(i, _)| i)
    }

    fn evict(&mut self, i: usize) {
        self.close(i);
        self.frames.sweep();
        self.stats.evictions += 1;
    }

    fn trim(&mut self) {
        while self.over_limits(0)
            && let Some(i) = self.evictable(true)
        {
            self.evict(i);
        }
    }

    /// Whether `extra` more surfaces (and a session, when nonzero) would exceed the ceilings.
    fn over_limits(&self, extra: u16) -> bool {
        let sessions = self.sessions.len() + usize::from(extra > 0);
        sessions > usize::from(self.limits.max_sessions)
            || self.held_surfaces() + u32::from(extra) > u32::from(self.limits.max_extra_surfaces)
    }

    /// Room for one more session: the surfaces it is charged. Evicts idle sessions first; a
    /// `live` need may also evict prepared ones, then shortens the queue to its minimum, and
    /// last has the decoders of other live runs opened again smaller.
    fn room(&mut self, live: bool) -> Result<u16, RunError> {
        self.frames.sweep();
        loop {
            let held = self.limits.held_per_run(self.queue);
            if !self.over_limits(held) {
                return Ok(held);
            }
            match self.evictable(live) {
                Some(i) => self.evict(i),
                None => break,
            }
        }
        if live {
            // A speculative job still owns its reservation. Let it return, then the
            // session can be switched or evicted. This isn't a permanent frame failure.
            if let Some(s) = self
                .sessions
                .iter()
                .find(|s| s.state == State::Opening && !self.live.contains(&s.key))
            {
                return Err(RunError::Opening(s.key.run));
            }
            let floor = self.limits.min_queue_frames;
            let held = self.limits.held_per_run(floor);
            if !self.over_limits(held) {
                self.queue = self.queue.min(floor);
                return Ok(held);
            }
            let live = self.live.len() as u16;
            if self.limits.queue_depth(live, self.wanted).is_some() {
                if self.share_out(live) {
                    return self.room(true);
                }
                if self.orphans() > 0 {
                    return Err(RunError::Crowded);
                }
            }
        }
        Err(RunError::Overload {
            live: self.live.len() as u16,
        })
    }

    /// Decoders opened while fewer runs were live may hold more surfaces than each can have now,
    /// and can't shrink. Closes those: they open again as they are asked for, with their share.
    /// Returns whether there were any.
    fn share_out(&mut self, live: u16) -> bool {
        // Besides the pictures on screen and the ones being decoded.
        let free = self.limits.max_extra_surfaces.saturating_sub(2 * live);
        let least = self.limits.min_queue_frames;
        let queue = (free / live.max(1))
            .saturating_sub(self.limits.held_per_run(0))
            .clamp(least, self.wanted.max(least));
        let share = self.limits.held_per_run(queue);
        let before = self.sessions.len();
        while let Some(i) = self
            .sessions
            .iter()
            .position(|s| s.state != State::Opening && s.held > share)
        {
            self.evict(i);
        }
        self.queue = queue;
        self.sessions.len() < before
    }

    fn resize_queue(&mut self) {
        let live = self.live.len() as u16;
        if self.limits.queue_depth(self.peak, self.wanted).is_none() {
            self.peak = 0;
        }
        self.queue = self
            .queue_for(self.peak.max(live))
            .or_else(|| self.queue_for(live))
            .unwrap_or(self.limits.min_queue_frames);
    }

    /// Existing live pools cannot shrink to make room, or grow when pressure clears.
    /// Divide only the uncommitted surfaces among the runs still to open.
    fn queue_for(&self, runs: u16) -> Option<u16> {
        let mut q = self.limits.queue_depth(runs, self.wanted)?;
        let mut remaining = runs.max(1);
        let mut free = u32::from(self.limits.max_extra_surfaces).checked_sub(self.orphans())?;
        let overhead = self.limits.held_per_run(0);
        for s in self.sessions.iter().filter(|s| self.live.contains(&s.key)) {
            free = free.checked_sub(u32::from(s.held))?;
            remaining = remaining.saturating_sub(1);
            q = q.min(s.held.checked_sub(overhead)?);
        }
        if let Some(per_run) = (free as u16).checked_div(remaining) {
            q = q.min(per_run.checked_sub(overhead)?);
        }
        (q >= self.limits.min_queue_frames).then_some(q)
    }

    /// The error a run failed with twice this epoch.
    fn failed(&self, key: RunKey) -> Option<Arc<str>> {
        self.strikes
            .iter()
            .find(|(k, e, n, _)| *k == key && *e == self.epoch && *n >= 2)
            .map(|(_, _, _, error)| Arc::clone(error))
    }

    /// Counts `by` failures of `key` this epoch.
    fn strike(&mut self, key: RunKey, error: &str, by: u8) {
        self.stats.failures += 1;
        let epoch = self.epoch;
        match self
            .strikes
            .iter_mut()
            .find(|(k, e, _, _)| *k == key && *e == epoch)
        {
            Some((_, _, n, last)) => {
                *n = n.saturating_add(by);
                *last = Arc::from(error);
            }
            None => self.strikes.push((key, epoch, by, Arc::from(error))),
        }
    }
}

/// Why no session could be had.
enum Opened {
    /// Not an error of the run: opening elsewhere, or no room.
    Busy(RunError),
    /// The provider could not open the source.
    Error(String),
}

/// The opener thread's part of [`CursorPool::prepare`]: switches the session handed over to
/// the job's file when it can take it (otherwise closes it) or opens a new one, then seeks to
/// the job's time and decodes the frame there and the next. `cancelled` is asked between
/// steps; a cancelled job comes back stale.
pub fn open_run(
    job: OpenJob,
    providers: &ProviderRegistry,
    cancelled: &dyn Fn(&OpenTicket) -> bool,
) -> OpenReply {
    let OpenJob {
        ticket,
        path,
        stream,
        at,
        prefs,
        reuse,
        control,
    } = job;
    let check = || {
        if cancelled(&ticket) {
            Err(MediaError::Cancelled)
        } else {
            control.check()
        }
    };
    // Kept outside the steps, so a cancelled job can hand its session back.
    let mut session = reuse;
    let result = (|| {
        check()?;
        if let Some(c) = &mut session
            && c.source() != ticket.source
            && !matches!(c.switch(&path, stream, ticket.source), Ok(true))
        {
            session = None;
        }
        check()?;
        let cursor = match &mut session {
            Some(c) => c,
            None => {
                let opened = providers.open_video(&path, stream, &prefs)?;
                session.insert(RunCursor::new(Cursor::new(path, opened), ticket.source))
            }
        };
        check()?;
        cursor.forget();
        let (answer, _) = cursor.frame_at(at, &control, &mut |_, _, _| {});
        if answer?.is_none() {
            return Err(MediaError::Unsupported("no frame to prepare".into()));
        }
        Ok(())
    })();
    // Cancellation during a provider call supersedes even an error from that call.
    match check().and(result) {
        Ok(()) => OpenReply {
            ticket,
            result: session.ok_or(MediaError::Cancelled),
            unused: None,
        },
        Err(e) => OpenReply {
            ticket,
            unused: session.filter(|_| e.is_cancelled()),
            result: Err(e),
        },
    }
}

/// Decodes `slot`'s resolved requests and seals it: reserves its runs, then fills each
/// pending picture from its run's session. Requests already decoded are kept, so after
/// [`RunError::Opening`] (wait for the opener's reply, accept it) or [`RunError::Crowded`] (let
/// go of earlier slots) calling again finishes the slot. Other run errors are recorded in the slot (the picture fails, [`Slot::error`] says
/// why) and decoding goes on.
pub fn decode_slot(
    slot: &mut Slot,
    sources: &Sources,
    pool: &mut CursorPool,
    providers: &ProviderRegistry,
) -> Result<(), RunError> {
    let mut report = SlotReport::default();
    let control = DecodeControl::none();
    decode_slot_with(slot, sources, pool, providers, &control, &mut report)
}

/// [`decode_slot`] that also stops with [`RunError::Cancelled`] once `control` is cancelled
/// (the slot keeps what it has; calling again finishes it) and adds what it did to `report`.
pub(crate) fn decode_slot_with(
    slot: &mut Slot,
    sources: &Sources,
    pool: &mut CursorPool,
    providers: &ProviderRegistry,
    control: &DecodeControl,
    report: &mut SlotReport,
) -> Result<(), RunError> {
    // Over the ceilings (more runs than they allow, or they came down while these run): the
    // queue is at its shortest, and runs there is no room for fail below. Ones that still have
    // their session go on, and a frame they complete is no failure.
    let _ = pool.reserve(slot);
    for i in 0..slot.requests.len() {
        if !matches!(slot.pictures[i], PictureState::Pending) {
            continue;
        }
        let request = slot.requests[i];
        let Some(source) = request.source.and_then(|id| sources.get(id)) else {
            slot.pictures[i] = PictureState::Offline;
            continue;
        };
        match pool.picture_with(&request, source, providers, control, i == 0, report) {
            Ok(picture) => slot.pictures[i] = PictureState::Ready(picture),
            Err(e @ (RunError::Opening(_) | RunError::Crowded | RunError::Cancelled)) => {
                return Err(e);
            }
            Err(e) => {
                let message: Arc<str> = Arc::from(e.to_string());
                slot.note_error(|| message.to_string());
                slot.pictures[i] = PictureState::Failed(message);
            }
        }
    }
    Ok(())
}
