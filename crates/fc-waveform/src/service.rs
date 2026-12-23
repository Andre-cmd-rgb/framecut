//! Requests with priority and cancellation, run on a few short-lived threads.
//!
//! Requests for the same stream share one job, so a source is decoded once however many
//! clips, panels or tickets want it. A job first looks for a summary that is already in
//! memory (some ticket still holds it), then on disk, and decodes only when both miss.
//!
//! Two priorities, as for thumbnails:
//!
//! - [`WaveformPriority::Visible`]: on screen or asked for. Has workers of its own, so it
//!   never waits for background work to finish.
//! - [`WaveformPriority::Background`]: media in the project but not on screen.
//!
//! How many of each run at once is [`Workers`]: at first what the power profile allows
//! (background work only plugged in), then what the service is given
//! ([`WaveformService::set_workers`]), which may be none. Work that gets no worker waits,
//! holding no thread.
//!
//! Workers start when there is runnable work and exit as soon as there is none. Nothing
//! polls or sleeps. Fewer workers take effect at once, since a long file takes a while: the
//! jobs that started last park after their current block (their threads blocked, using no
//! CPU) and continue where they were when they may again, or stop when they are cancelled.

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
use fc_power::{PowerProfile, Workers};

use crate::WaveformError;
use crate::cache::{FileStamp, WaveformCache, WaveformKey, providers_key};
use crate::decode::{WaveformSpec, probe_format, summarize};
use crate::summary::Waveform;

/// How urgent a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WaveformPriority {
    /// On screen, or asked for by the user.
    Visible,
    /// Not on screen.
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

type Listener = dyn Fn(Workers) + Send + Sync;

#[derive(Default)]
struct State {
    next_ticket: u64,
    next_job: u64,
    jobs: HashMap<u64, Job>,
    by_source: HashMap<SourceKey, u64>,
    lanes: [VecDeque<u64>; 2],
    /// Jobs with a worker, in the order they started.
    running: Vec<u64>,
    /// Workers each lane may have.
    limits: [usize; 2],
    threads: usize,
    /// Jobs whose workers are parked. A job told to go on stays listed until its worker
    /// wakes.
    parked: Vec<u64>,
    /// Hears how many workers the jobs could use, when that changes, and what it heard last.
    listener: Option<Box<Listener>>,
    told: Option<Workers>,
    /// Summaries someone still holds, so a repeat request needs no disk read.
    loaded: HashMap<WaveformKey, Weak<Waveform>>,
}

impl State {
    /// The lane a running job counts in: its most urgent ticket's. `None` when it is to stop.
    fn lane_of(&self, job_id: u64) -> Option<usize> {
        let job = self.jobs.get(&job_id)?;
        if job.cancel.load(Ordering::Acquire) {
            return None;
        }
        job.waiters.iter().map(|(_, p)| p.lane()).min()
    }

    fn running_in(&self, lane: usize) -> impl Iterator<Item = u64> + '_ {
        let running = self.running.iter().copied();
        running.filter(move |&id| self.lane_of(id) == Some(lane))
    }

    /// Whether `lane` may start another job.
    fn has_room(&self, lane: usize) -> bool {
        self.running_in(lane).count() < self.limits[lane]
    }

    /// Whether a running job should park: its lane has fewer workers than jobs that started
    /// before it.
    fn should_park(&self, job_id: u64) -> bool {
        self.lane_of(job_id).is_some_and(|lane| {
            let before = self.running_in(lane).take_while(|&id| id != job_id);
            before.count() >= self.limits[lane]
        })
    }

    /// Tells the listener how many workers the jobs could use, if that changed.
    fn tell(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        let jobs = |lane: usize| {
            let jobs = self.lanes[lane].len() + self.running_in(lane).count();
            jobs.min(Workers::MOST.into()) as u16
        };
        let now = Workers {
            on_screen: jobs(0),
            background: jobs(1),
        };
        if self.told != Some(now) {
            listener(now);
            self.told = Some(now);
        }
    }

    fn most_threads(&self) -> usize {
        self.limits.iter().sum()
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
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// After a change to the jobs, their priorities or the limits: starts workers for what
    /// became runnable and wakes parked jobs, which may continue or stop.
    fn update(self: &Arc<Self>, s: &mut State) {
        s.tell();
        self.spawn_needed(s);
        self.changed.notify_all();
    }

    /// Blocks a running job between blocks while [`State::should_park`] says so.
    fn park(self: &Arc<Self>, job_id: u64) {
        let mut s = self.lock();
        if !s.should_park(job_id) {
            return;
        }
        s.parked.push(job_id);
        // Its thread no longer counts, which can leave room for work of the other priority.
        self.update(&mut s);
        while s.should_park(job_id) {
            s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.parked.retain(|&id| id != job_id);
    }

    fn spawn_needed(self: &Arc<Self>, s: &mut State) {
        let runnable: usize = (0..2)
            .map(|l| {
                let room = s.limits[l].saturating_sub(s.running_in(l).count());
                s.lanes[l].len().min(room)
            })
            .sum();
        let busy = s.running.len();
        // Threads between jobs pick up work themselves. Parked ones use no CPU and don't
        // count against the limit.
        let between = s.threads.saturating_sub(busy);
        let want = runnable
            .saturating_sub(between)
            .min(s.most_threads().saturating_sub(s.threads - s.parked.len()));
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

    fn run(self: &Arc<Self>, job_id: u64, spec: &WaveformSpec, cancel: &AtomicBool) -> Outcome {
        match self.try_run(job_id, spec, cancel) {
            Ok((key, waveform, cached)) => Outcome::Ready(key, waveform, cached),
            Err(WaveformError::Cancelled) => Outcome::Cancelled,
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }

    fn try_run(
        self: &Arc<Self>,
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
            self.park(job_id);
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
        let picked = if s.threads - s.parked.len() > s.most_threads() {
            None
        } else {
            (0..2).find_map(|lane| match s.has_room(lane) {
                true => s.lanes[lane].pop_front(),
                false => None,
            })
        };
        let Some(job_id) = picked else {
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
        s.running.push(job_id);
        drop(s);
        let outcome = catch_unwind(AssertUnwindSafe(|| shared.run(job_id, &spec, &cancel)))
            .unwrap_or_else(|_| Outcome::Failed("waveform job panicked".into()));
        s = shared.lock();
        s.running.retain(|&id| id != job_id);
        shared.finish(&mut s, job_id, outcome);
        s.tell();
        shared.changed.notify_all();
    }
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
        self.shared.update(&mut s);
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
        self.shared.update(&mut s);
    }
}

fn lane_limits(workers: Workers) -> [usize; 2] {
    [workers.on_screen, workers.background].map(usize::from)
}

/// Summarizes audio streams on a small pool, visible requests first.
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
        let state = State {
            next_ticket: 1,
            next_job: 1,
            limits: lane_limits(Workers::alone(power, power.background.waveforms)),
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
                // A visible ticket joining a parked job may let it continue.
                s.requeue(job_id, false);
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
        self.shared.update(&mut s);
        WaveformTicket {
            id: ticket,
            job: job_id,
            shared: Arc::clone(&self.shared),
        }
    }

    /// How many jobs run at once from now on. With fewer than are running, the ones that
    /// started last park after their current block until they may go on.
    pub fn set_workers(&self, workers: Workers) {
        let mut s = self.shared.lock();
        s.limits = lane_limits(workers);
        self.shared.update(&mut s);
    }

    /// Calls `listener` with the workers the jobs could use, now and whenever that changes,
    /// from whichever thread changed it: it must not wait or call the service.
    pub fn on_demand(&self, listener: impl Fn(Workers) + Send + Sync + 'static) {
        let mut s = self.shared.lock();
        s.listener = Some(Box::new(listener));
        s.told = None;
        s.tell();
    }

    /// Withdraws every waiting background job, for example after a big scroll.
    pub fn cancel_background(&self) {
        let mut s = self.shared.lock();
        let waiting: Vec<u64> = s.lanes[1].iter().copied().collect();
        for job_id in waiting {
            s.drop_waiting(job_id);
        }
        self.shared.update(&mut s);
    }

    /// Jobs waiting, including ones that get no worker now.
    pub fn queued(&self) -> usize {
        let s = self.shared.lock();
        s.lanes[0].len() + s.lanes[1].len()
    }

    /// Live worker threads, parked ones included.
    pub fn threads(&self) -> usize {
        self.shared.lock().threads
    }

    /// Blocks until no worker is doing anything: every worker has exited, which happens once
    /// nothing runnable is left, or is parked. Jobs that get no worker stay queued or parked.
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
