//! Requests with priority and cancellation, run on a few short-lived threads.
//!
//! Requests for the same stream share one job, so a source is decoded once however many
//! clips, panels or tickets want it. A job first looks for a summary that is already in
//! memory (some ticket still holds it), then on disk, and decodes only when both miss.
//!
//! Two priorities, as for thumbnails:
//!
//! - [`WaveformPriority::Visible`]: on screen or asked for. Runs in every power profile, on
//!   up to `decoder_threads` (at most 4) workers of its own, so it never waits for
//!   background work to finish.
//! - [`WaveformPriority::Background`]: media in the project but not on screen. Runs only when
//!   the profile allows background waveforms (plugged in) and background work is not
//!   paused, with at most `background_threads` workers; otherwise it waits, holding no
//!   thread, until the profile changes or it is cancelled.
//!
//! Workers start when there is runnable work and exit as soon as there is none. Nothing
//! polls or sleeps. A new power profile changes how many jobs start at the next job
//! boundary, except that background work stops at once: a background job already decoding
//! parks after its current block (its thread blocked, using no CPU) and continues where it
//! was when background work is allowed again, a ticket raises it to visible, or it is
//! cancelled.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use fc_core::Time;
use fc_media::{AudioFormat, MediaError, ProviderRegistry};
use fc_power::PowerProfile;

use crate::WaveformError;
use crate::cache::{FileStamp, WaveformCache, WaveformKey, providers_key};
use crate::decode::{WaveformSpec, probe_format, summarize};
use crate::summary::Waveform;

/// How urgent a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaveformPriority {
    /// On screen, or asked for by the user: runs in every power profile.
    Visible,
    /// Not on screen: runs only when the power profile allows background waveforms.
    Background,
}

impl WaveformPriority {
    fn lane(self) -> usize {
        match self {
            WaveformPriority::Visible => 0,
            WaveformPriority::Background => 1,
        }
    }
}

/// Results from a [`WaveformService`]. A cancelled ticket gets no events sent after
/// [`WaveformTicket::cancel`] returns, but ones sent before may still be in the channel;
/// match events against the tickets you hold.
#[derive(Debug, Clone)]
pub enum WaveformEvent {
    /// Decoding is under way. Sent at most once per progress interval, so short jobs send
    /// none.
    Progress {
        ticket: u64,
        /// Audio summarized so far.
        summarized: Time,
        /// The stream's duration, if known.
        duration: Option<Time>,
    },
    Ready {
        ticket: u64,
        waveform: Arc<Waveform>,
        /// Found in memory or on disk rather than decoded.
        cached: bool,
    },
    Failed {
        ticket: u64,
        error: String,
    },
}

impl WaveformEvent {
    pub fn ticket(&self) -> u64 {
        match self {
            WaveformEvent::Progress { ticket, .. }
            | WaveformEvent::Ready { ticket, .. }
            | WaveformEvent::Failed { ticket, .. } => *ticket,
        }
    }

    /// For progress events with a known duration, the fraction done (0…1).
    pub fn fraction(&self) -> Option<f64> {
        match self {
            WaveformEvent::Progress {
                summarized,
                duration: Some(d),
                ..
            } if *d > Time::ZERO => Some((summarized.as_secs_f64() / d.as_secs_f64()).min(1.0)),
            _ => None,
        }
    }
}

/// Settings for a [`WaveformService`].
#[derive(Debug, Clone)]
pub struct WaveformOptions {
    /// Holds the summary cache (see [`crate::WAVEFORM_DIR`]); `None` disables it.
    pub cache_dir: Option<PathBuf>,
    /// Least time between progress events of one job.
    pub progress_interval: Duration,
}

impl Default for WaveformOptions {
    fn default() -> Self {
        WaveformOptions {
            cache_dir: None,
            progress_interval: Duration::from_millis(250),
        }
    }
}

/// Requests for the same stream share a job.
type SourceKey = (PathBuf, u32, Option<AudioFormat>);

struct Job {
    spec: WaveformSpec,
    source: SourceKey,
    /// Tickets waiting for this job and the priority each asked for.
    waiters: Vec<(u64, WaveformPriority)>,
    cancel: Arc<AtomicBool>,
    /// The lane it waits in; `None` while running.
    lane: Option<usize>,
}

#[derive(Default)]
struct State {
    next_ticket: u64,
    next_job: u64,
    jobs: HashMap<u64, Job>,
    by_source: HashMap<SourceKey, u64>,
    lanes: [VecDeque<u64>; 2],
    running: [usize; 2],
    limits: [usize; 2],
    max_threads: usize,
    threads: usize,
    /// Jobs whose workers are parked while background work is held. A job told to go on
    /// stays listed until its worker wakes.
    parked: Vec<u64>,
    background_paused: bool,
    /// Summaries someone still holds, so a repeat request needs no disk read.
    loaded: HashMap<WaveformKey, Weak<Waveform>>,
}

impl State {
    fn limit(&self, lane: usize) -> usize {
        if lane == 1 && self.background_paused {
            0
        } else {
            self.limits[lane]
        }
    }

    /// Whether background work may not run now.
    fn background_held(&self) -> bool {
        self.limit(1) == 0
    }

    /// Whether a running job should park: background work is held and no ticket that
    /// wants it is visible. A job that is gone or cancelled stops instead.
    fn should_park(&self, job_id: u64) -> bool {
        self.background_held()
            && self.jobs.get(&job_id).is_some_and(|job| {
                !job.cancel.load(Ordering::Acquire)
                    && job
                        .waiters
                        .iter()
                        .all(|&(_, p)| p == WaveformPriority::Background)
            })
    }

    /// Parked workers that are to stay parked; ones told to go on count as busy.
    fn held_parked(&self) -> usize {
        self.parked
            .iter()
            .filter(|&&id| self.should_park(id))
            .count()
    }

    /// Moves a waiting job to the lane of its most urgent ticket; to the front if asked.
    fn requeue(&mut self, job_id: u64, front: bool) {
        let State { jobs, lanes, .. } = self;
        let Some(job) = jobs.get_mut(&job_id) else {
            return;
        };
        let Some(lane) = job.lane else {
            return;
        };
        let want = job
            .waiters
            .iter()
            .map(|(_, p)| p.lane())
            .min()
            .unwrap_or(lane);
        if want == lane && !front {
            return;
        }
        lanes[lane].retain(|&id| id != job_id);
        job.lane = Some(want);
        if front {
            lanes[want].push_front(job_id);
        } else {
            lanes[want].push_back(job_id);
        }
    }

    /// Forgets a job that has not started.
    fn drop_waiting(&mut self, job_id: u64) {
        if let Some(job) = self.jobs.remove(&job_id) {
            job.cancel.store(true, Ordering::Release);
            if let Some(lane) = job.lane {
                self.lanes[lane].retain(|&id| id != job_id);
            }
            if self.by_source.get(&job.source) == Some(&job_id) {
                self.by_source.remove(&job.source);
            }
        }
    }
}

enum Outcome {
    Ready(WaveformKey, Arc<Waveform>, bool),
    Failed(String),
    Cancelled,
}

struct Shared {
    registry: ProviderRegistry,
    cache: WaveformCache,
    providers: String,
    progress_interval: Duration,
    events: Sender<WaveformEvent>,
    state: Mutex<State>,
    /// Signalled whenever a job finishes, a worker exits or parks, or anything a parked job
    /// waits for changes (limits, priorities, cancellation).
    changed: Condvar,
    /// [`State::background_held`], readable between blocks without the lock.
    background_held: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// After a change to limits or pausing: publish whether background work is held, start
    /// workers for what became runnable and wake parked jobs that may continue.
    fn limits_changed(self: &Arc<Self>, s: &mut State) {
        self.background_held
            .store(s.background_held(), Ordering::Release);
        self.spawn_needed(s);
        self.changed.notify_all();
    }

    /// Blocks a running job between blocks while [`State::should_park`] says so.
    fn park(&self, job_id: u64) {
        let mut s = self.lock();
        if !s.should_park(job_id) {
            return;
        }
        s.parked.push(job_id);
        self.changed.notify_all();
        while s.should_park(job_id) {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.parked.retain(|&id| id != job_id);
    }

    fn spawn_needed(self: &Arc<Self>, s: &mut State) {
        let runnable: usize = (0..2)
            .map(|l| {
                s.lanes[l]
                    .len()
                    .min(s.limit(l).saturating_sub(s.running[l]))
            })
            .sum();
        let busy: usize = s.running.iter().sum();
        // Threads between jobs pick up work themselves. Parked ones use no CPU and don't
        // count against the limit.
        let between = s.threads.saturating_sub(busy);
        let want = runnable
            .saturating_sub(between)
            .min(s.max_threads.saturating_sub(s.threads - s.parked.len()));
        for _ in 0..want {
            let shared = Arc::clone(self);
            let spawned = std::thread::Builder::new()
                .name("fc-waveform".into())
                .spawn(move || worker(shared));
            match spawned {
                Ok(_) => s.threads += 1,
                Err(_) => break,
            }
        }
    }

    fn run(&self, job_id: u64, spec: &WaveformSpec, cancel: &AtomicBool) -> Outcome {
        match self.try_run(job_id, spec, cancel) {
            Ok((key, waveform, cached)) => Outcome::Ready(key, waveform, cached),
            Err(WaveformError::Cancelled) => Outcome::Cancelled,
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }

    fn try_run(
        &self,
        job_id: u64,
        spec: &WaveformSpec,
        cancel: &AtomicBool,
    ) -> Result<(WaveformKey, Arc<Waveform>, bool), WaveformError> {
        if cancel.load(Ordering::Acquire) {
            return Err(WaveformError::Cancelled);
        }
        let path = std::path::absolute(&spec.path).unwrap_or_else(|_| spec.path.clone());
        let stamp = FileStamp::read(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                WaveformError::Media(MediaError::NotFound(path.clone()))
            }
            _ => WaveformError::Io {
                path: path.clone(),
                source: e,
            },
        })?;
        let (format, duration) = match spec.format {
            Some(format) => (format, spec.duration),
            None => probe_format(&self.registry, &path, spec.stream)?,
        };
        let key = WaveformKey::new(&path, stamp, spec.stream, &self.providers, format);
        let held = self.lock().loaded.get(&key).and_then(Weak::upgrade);
        if let Some(waveform) = held {
            return Ok((key, waveform, true));
        }
        if let Some(waveform) = self.cache.load(&key) {
            return Ok((key, Arc::new(waveform), true));
        }
        let mut last = Instant::now();
        let waveform = summarize(&self.registry, &path, spec.stream, format, cancel, |done| {
            if self.background_held.load(Ordering::Acquire) {
                self.park(job_id);
            }
            if last.elapsed() >= self.progress_interval {
                last = Instant::now();
                self.progress(job_id, done, duration);
            }
        })?;
        // Another file may have taken the path's place while this one was read.
        if FileStamp::read(&path).is_ok_and(|now| now == stamp) {
            let _ = self.cache.store(&key, &waveform);
        }
        Ok((key, Arc::new(waveform), false))
    }

    fn progress(&self, job_id: u64, summarized: Time, duration: Option<Time>) {
        let s = self.lock();
        let Some(job) = s.jobs.get(&job_id) else {
            return;
        };
        if job.cancel.load(Ordering::Acquire) {
            return;
        }
        for &(ticket, _) in &job.waiters {
            let _ = self.events.send(WaveformEvent::Progress {
                ticket,
                summarized,
                duration,
            });
        }
    }

    /// Records the outcome and tells every ticket still waiting. Holding the lock while
    /// sending means a ticket cancelled before this point never hears about the job.
    fn finish(&self, s: &mut State, job_id: u64, outcome: Outcome) {
        let Some(job) = s.jobs.remove(&job_id) else {
            return;
        };
        if s.by_source.get(&job.source) == Some(&job_id) {
            s.by_source.remove(&job.source);
        }
        let cancelled = job.cancel.load(Ordering::Acquire);
        match outcome {
            Outcome::Ready(key, waveform, cached) => {
                s.loaded.retain(|_, w| w.strong_count() > 0);
                s.loaded.insert(key, Arc::downgrade(&waveform));
                if !cancelled {
                    for &(ticket, _) in &job.waiters {
                        let _ = self.events.send(WaveformEvent::Ready {
                            ticket,
                            waveform: Arc::clone(&waveform),
                            cached,
                        });
                    }
                }
            }
            Outcome::Failed(error) if !cancelled => {
                for &(ticket, _) in &job.waiters {
                    let _ = self.events.send(WaveformEvent::Failed {
                        ticket,
                        error: error.clone(),
                    });
                }
            }
            Outcome::Failed(_) | Outcome::Cancelled => {}
        }
    }
}

fn worker(shared: Arc<Shared>) {
    let mut s = shared.lock();
    loop {
        let picked = if s.threads - s.parked.len() > s.max_threads {
            None
        } else {
            (0..2).find_map(|lane| {
                if s.running[lane] < s.limit(lane) {
                    s.lanes[lane].pop_front().map(|id| (lane, id))
                } else {
                    None
                }
            })
        };
        let Some((lane, job_id)) = picked else {
            s.threads -= 1;
            shared.changed.notify_all();
            return;
        };
        let Some(job) = s.jobs.get_mut(&job_id) else {
            continue;
        };
        job.lane = None;
        let spec = job.spec.clone();
        let cancel = Arc::clone(&job.cancel);
        s.running[lane] += 1;
        drop(s);
        let outcome = catch_unwind(AssertUnwindSafe(|| shared.run(job_id, &spec, &cancel)))
            .unwrap_or_else(|_| Outcome::Failed("waveform job panicked".into()));
        s = shared.lock();
        s.running[lane] -= 1;
        shared.finish(&mut s, job_id, outcome);
        shared.changed.notify_all();
    }
}

/// Most workers in all, and per lane. Each lane has its own workers, so visible requests
/// never wait for background jobs to finish.
fn limits(power: &PowerProfile) -> (usize, [usize; 2]) {
    let visible = usize::from(power.decoder_threads).clamp(1, 4);
    let background = if power.background.waveforms {
        usize::from(power.background_threads).clamp(1, 4)
    } else {
        0
    };
    (visible + background, [visible, background])
}

/// A pending request. Dropping it does not cancel it; call [`WaveformTicket::cancel`].
pub struct WaveformTicket {
    id: u64,
    job: u64,
    shared: Arc<Shared>,
}

impl fmt::Debug for WaveformTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaveformTicket")
            .field("id", &self.id)
            .field("job", &self.job)
            .finish()
    }
}

impl WaveformTicket {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Withdraws this request: no more events for it. When no other ticket wants the
    /// stream, its job is dropped, or stopped at the next block if it is decoding (nothing
    /// is cached then).
    pub fn cancel(&self) {
        let mut s = self.shared.lock();
        let Some(job) = s.jobs.get_mut(&self.job) else {
            return;
        };
        job.waiters.retain(|&(t, _)| t != self.id);
        if !job.waiters.is_empty() {
            s.requeue(self.job, false);
        } else if job.lane.is_some() {
            s.drop_waiting(self.job);
        } else {
            // Running: the worker stops at the next block; new requests start a new job.
            job.cancel.store(true, Ordering::Release);
            let source = job.source.clone();
            if s.by_source.get(&source) == Some(&self.job) {
                s.by_source.remove(&source);
            }
        }
        // A parked job may now stop, or park because only background tickets are left.
        self.shared.changed.notify_all();
    }

    /// Changes this request's priority and moves a waiting job to the front of its lane,
    /// for example when its clip scrolls into view. A parked job raised to visible
    /// continues at once.
    pub fn set_priority(&self, priority: WaveformPriority) {
        let mut s = self.shared.lock();
        let Some(job) = s.jobs.get_mut(&self.job) else {
            return;
        };
        for waiter in &mut job.waiters {
            if waiter.0 == self.id {
                waiter.1 = priority;
            }
        }
        s.requeue(self.job, true);
        self.shared.spawn_needed(&mut s);
        self.shared.changed.notify_all();
    }
}

/// Summarizes audio streams on a small pool, visible requests first, within the power
/// profile.
pub struct WaveformService {
    shared: Arc<Shared>,
}

impl fmt::Debug for WaveformService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.shared.lock();
        f.debug_struct("WaveformService")
            .field("queued", &[s.lanes[0].len(), s.lanes[1].len()])
            .field("running", &s.running)
            .field("threads", &s.threads)
            .field("parked", &s.parked.len())
            .field("limits", &s.limits)
            .finish_non_exhaustive()
    }
}

impl WaveformService {
    /// A service and the channel its events arrive on. `cache_dir` holds the summary cache;
    /// `None` disables it.
    pub fn new(
        registry: ProviderRegistry,
        cache_dir: Option<&Path>,
        power: &PowerProfile,
    ) -> (WaveformService, Receiver<WaveformEvent>) {
        WaveformService::with_options(
            registry,
            WaveformOptions {
                cache_dir: cache_dir.map(Path::to_path_buf),
                ..WaveformOptions::default()
            },
            power,
        )
    }

    pub fn with_options(
        registry: ProviderRegistry,
        options: WaveformOptions,
        power: &PowerProfile,
    ) -> (WaveformService, Receiver<WaveformEvent>) {
        let (tx, rx) = channel();
        let (max_threads, lane_limits) = limits(power);
        let state = State {
            next_ticket: 1,
            next_job: 1,
            limits: lane_limits,
            max_threads,
            ..State::default()
        };
        let shared = Arc::new(Shared {
            providers: providers_key(&registry),
            registry,
            cache: options
                .cache_dir
                .as_deref()
                .map_or_else(WaveformCache::disabled, WaveformCache::new),
            progress_interval: options.progress_interval,
            events: tx,
            background_held: AtomicBool::new(state.background_held()),
            state: Mutex::new(state),
            changed: Condvar::new(),
        });
        (WaveformService { shared }, rx)
    }

    /// Queues a request. Its events carry the ticket's id. A request for a stream that is
    /// already queued or decoding joins that job.
    pub fn request(&self, mut spec: WaveformSpec, priority: WaveformPriority) -> WaveformTicket {
        // One spelling per file, so every request for it shares the job.
        if let Ok(path) = std::path::absolute(&spec.path) {
            spec.path = path;
        }
        let mut s = self.shared.lock();
        let ticket = s.next_ticket;
        s.next_ticket += 1;
        let source: SourceKey = (spec.path.clone(), spec.stream, spec.format);
        let job_id = match s.by_source.get(&source) {
            Some(&job_id) => {
                let job = s.jobs.get_mut(&job_id).expect("indexed jobs exist");
                job.waiters.push((ticket, priority));
                if job.spec.duration.is_none() {
                    job.spec.duration = spec.duration;
                }
                s.requeue(job_id, false);
                // A visible ticket joining a parked job lets it continue.
                self.shared.changed.notify_all();
                job_id
            }
            None => {
                let job_id = s.next_job;
                s.next_job += 1;
                s.jobs.insert(
                    job_id,
                    Job {
                        spec,
                        source: source.clone(),
                        waiters: vec![(ticket, priority)],
                        cancel: Arc::new(AtomicBool::new(false)),
                        lane: Some(priority.lane()),
                    },
                );
                s.by_source.insert(source, job_id);
                s.lanes[priority.lane()].push_back(job_id);
                job_id
            }
        };
        self.shared.spawn_needed(&mut s);
        WaveformTicket {
            id: ticket,
            job: job_id,
            shared: Arc::clone(&self.shared),
        }
    }

    /// Applies a new power profile: thread counts at the next job boundary, and when it
    /// allows no background waveforms, running background jobs park after their current
    /// block.
    pub fn set_power_profile(&self, power: &PowerProfile) {
        let mut s = self.shared.lock();
        let (max_threads, lane_limits) = limits(power);
        s.max_threads = max_threads;
        s.limits = lane_limits;
        self.shared.limits_changed(&mut s);
    }

    /// Holds background jobs while a playback frame is at risk, whatever the profile allows:
    /// waiting ones don't start and running ones park after their current block. Visible
    /// requests still run.
    pub fn set_background_paused(&self, paused: bool) {
        let mut s = self.shared.lock();
        s.background_paused = paused;
        self.shared.limits_changed(&mut s);
    }

    /// Withdraws every waiting background job, for example after a big scroll.
    pub fn cancel_background(&self) {
        let mut s = self.shared.lock();
        let waiting: Vec<u64> = s.lanes[1].iter().copied().collect();
        for job_id in waiting {
            s.drop_waiting(job_id);
        }
        self.shared.changed.notify_all();
    }

    /// Jobs waiting, including background ones held by the power profile.
    pub fn queued(&self) -> usize {
        let s = self.shared.lock();
        s.lanes[0].len() + s.lanes[1].len()
    }

    /// Live worker threads, parked ones included.
    pub fn threads(&self) -> usize {
        self.shared.lock().threads
    }

    /// Blocks until no worker is doing anything: every worker has exited, which happens once
    /// nothing runnable is left, or is parked in a held background job. Held background jobs
    /// stay queued or parked.
    pub fn wait_idle(&self) {
        let mut s = self.shared.lock();
        while s.threads > s.held_parked() {
            s = self
                .shared
                .changed
                .wait(s)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for WaveformService {
    /// Drops waiting jobs and stops running ones, parked ones included, at their next
    /// block.
    fn drop(&mut self) {
        let mut s = self.shared.lock();
        let ids: Vec<u64> = s.jobs.keys().copied().collect();
        for job_id in ids {
            if s.jobs[&job_id].lane.is_some() {
                s.drop_waiting(job_id);
            } else {
                s.jobs[&job_id].cancel.store(true, Ordering::Release);
            }
        }
        s.by_source.clear();
        self.shared.changed.notify_all();
    }
}
