//! A small work pool: lanes in priority order, a concurrency limit per lane, and threads that
//! start when there is work and exit as soon as there is none.
//!
//! Nothing polls or sleeps. A worker takes the first runnable job from the highest-priority
//! lane (lane 0 first); when no lane has one, it exits. Submitting work or raising a limit
//! starts only as many workers as can do something. A lane with limit 0 is paused: its jobs
//! wait, holding no thread, until the limit is raised or they are taken out.
//!
//! "Low priority" here means scheduling order and a small worker count. OS thread priorities
//! are platform APIs and stay out of this crate.

use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

type RunFn<J, S> = dyn Fn(J, &WorkPool<J, S>, &mut S) + Send + Sync;
type Listener = dyn Fn(&[usize]) + Send + Sync;

pub(crate) struct WorkPool<J: Send + 'static, S: Default + 'static = ()> {
    inner: Arc<Inner<J, S>>,
}

impl<J: Send + 'static, S: Default + 'static> Clone for WorkPool<J, S> {
    fn clone(&self) -> Self {
        WorkPool {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<J: Send + 'static, S: Default + 'static> fmt::Debug for WorkPool<J, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.lock();
        f.debug_struct("WorkPool")
            .field("name", &self.inner.name)
            .field("threads", &s.threads)
            .field("max_threads", &s.max_threads)
            .field(
                "lanes",
                &s.lanes
                    .iter()
                    .map(|l| (l.queue.len(), l.running, l.limit))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

struct Inner<J: Send + 'static, S: Default + 'static> {
    name: &'static str,
    state: Mutex<State<J>>,
    /// Signalled whenever a job finishes or a worker exits.
    changed: Condvar,
    run: Box<RunFn<J, S>>,
}

struct State<J> {
    lanes: Vec<Lane<J>>,
    threads: usize,
    max_threads: usize,
    /// Hears how many jobs each lane has, waiting or running, whenever that changes.
    listener: Option<Box<Listener>>,
    /// What it heard last. Counts stop at `most`: a longer queue is no news.
    told: Vec<usize>,
    most: usize,
}

impl<J> State<J> {
    fn tell(&mut self) {
        let Some(listener) = &self.listener else {
            return;
        };
        let most = self.most;
        let jobs = |l: &Lane<J>| (l.queue.len() + l.running).min(most);
        if !self.lanes.iter().map(jobs).eq(self.told.iter().copied()) {
            self.told = self.lanes.iter().map(jobs).collect();
            listener(&self.told);
        }
    }
}

struct Lane<J> {
    queue: VecDeque<J>,
    running: usize,
    limit: usize,
}

impl<J: Send + 'static> WorkPool<J, ()> {
    /// A pool with `lanes` lanes, all paused until [`WorkPool::set_limits`].
    pub fn new(
        name: &'static str,
        lanes: usize,
        run: impl Fn(J, &WorkPool<J, ()>) + Send + Sync + 'static,
    ) -> WorkPool<J, ()> {
        WorkPool::new_with_state(name, lanes, move |job, pool, ()| run(job, pool))
    }
}

impl<J: Send + 'static, S: Default + 'static> WorkPool<J, S> {
    /// A pool whose workers each keep a thread-local `S` across consecutive jobs and drop it
    /// as soon as the worker exits when idle.
    pub fn new_with_state(
        name: &'static str,
        lanes: usize,
        run: impl Fn(J, &WorkPool<J, S>, &mut S) + Send + Sync + 'static,
    ) -> WorkPool<J, S> {
        WorkPool {
            inner: Arc::new(Inner {
                name,
                state: Mutex::new(State {
                    lanes: (0..lanes)
                        .map(|_| Lane {
                            queue: VecDeque::new(),
                            running: 0,
                            limit: 0,
                        })
                        .collect(),
                    threads: 0,
                    max_threads: 0,
                    listener: None,
                    told: Vec::new(),
                    most: 0,
                }),
                changed: Condvar::new(),
                run: Box::new(run),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<J>> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Sets the thread cap and each lane's concurrency limit. Takes effect at the next job
    /// boundary; running jobs are never interrupted.
    pub fn set_limits(&self, max_threads: usize, lane_limits: &[usize]) {
        let mut s = self.lock();
        s.max_threads = max_threads;
        for (lane, &limit) in s.lanes.iter_mut().zip(lane_limits) {
            lane.limit = limit;
        }
        self.spawn_needed(&mut s);
    }

    /// Calls `listener` with the jobs each lane has, waiting or running, now and whenever
    /// that changes. Counts stop at `most`. It is called with the pool locked: it must not
    /// wait or call the pool.
    pub fn on_jobs(&self, most: usize, listener: impl Fn(&[usize]) + Send + Sync + 'static) {
        let mut s = self.lock();
        s.listener = Some(Box::new(listener));
        s.most = most;
        s.told = Vec::new();
        s.tell();
    }

    /// Queues a job at the back (or front) of a lane.
    pub fn push(&self, lane: usize, job: J, front: bool) {
        let mut s = self.lock();
        let queue = &mut s.lanes[lane].queue;
        if front {
            queue.push_front(job);
        } else {
            queue.push_back(job);
        }
        s.tell();
        self.spawn_needed(&mut s);
    }

    /// Takes queued jobs for which `take` returns true out of every lane. Running jobs are
    /// not affected.
    pub fn take_where(&self, take: impl FnMut(&J) -> bool) -> Vec<J> {
        let mut s = self.lock();
        let taken = self.take(&mut s, take);
        s.tell();
        taken
    }

    fn take(&self, s: &mut State<J>, mut take: impl FnMut(&J) -> bool) -> Vec<J> {
        let mut taken = Vec::new();
        for lane in &mut s.lanes {
            let mut kept = VecDeque::with_capacity(lane.queue.len());
            for job in lane.queue.drain(..) {
                if take(&job) {
                    taken.push(job);
                } else {
                    kept.push_back(job);
                }
            }
            lane.queue = kept;
        }
        if !taken.is_empty() {
            self.inner.changed.notify_all();
        }
        taken
    }

    /// Takes every queued job out of one lane.
    pub fn take_lane(&self, lane: usize) -> Vec<J> {
        let mut s = self.lock();
        let taken: Vec<J> = s.lanes[lane].queue.drain(..).collect();
        if !taken.is_empty() {
            self.inner.changed.notify_all();
        }
        s.tell();
        taken
    }

    /// Moves queued jobs matching `pred` to the front of `lane`, keeping their order.
    pub fn move_to_front(&self, lane: usize, pred: impl FnMut(&J) -> bool) -> usize {
        let mut s = self.lock();
        let moved = self.take(&mut s, pred);
        let n = moved.len();
        for job in moved.into_iter().rev() {
            s.lanes[lane].queue.push_front(job);
        }
        s.tell();
        self.spawn_needed(&mut s);
        n
    }

    /// Jobs waiting in all lanes, including paused ones.
    pub fn queued(&self) -> usize {
        self.lock().lanes.iter().map(|l| l.queue.len()).sum()
    }

    /// Live worker threads.
    #[cfg(test)]
    pub fn threads(&self) -> usize {
        self.lock().threads
    }

    /// Blocks until every worker has exited, which happens once nothing runnable is left.
    /// Jobs in paused lanes stay queued. Must not be called from inside a job.
    pub fn wait_idle(&self) {
        let mut s = self.lock();
        while s.threads > 0 {
            s = self
                .inner
                .changed
                .wait(s)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn spawn_needed(&self, s: &mut State<J>) {
        let runnable: usize = s
            .lanes
            .iter()
            .map(|l| l.queue.len().min(l.limit.saturating_sub(l.running)))
            .sum();
        let busy: usize = s.lanes.iter().map(|l| l.running).sum();
        // Threads between jobs will pick up work themselves.
        let between = s.threads.saturating_sub(busy);
        let want = runnable
            .saturating_sub(between)
            .min(s.max_threads.saturating_sub(s.threads));
        for _ in 0..want {
            let inner = Arc::clone(&self.inner);
            let spawned = std::thread::Builder::new()
                .name(format!("fc-catalog-{}", self.inner.name))
                .spawn(move || worker(WorkPool { inner }));
            match spawned {
                Ok(_) => s.threads += 1,
                Err(_) => break,
            }
        }
    }
}

/// The message of a caught panic, for an error report.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "a job panicked".to_string()
    }
}

fn worker<J: Send + 'static, S: Default + 'static>(pool: WorkPool<J, S>) {
    let mut local = S::default();
    // Whether `local` may hold something a job left (an open decoder).
    let mut used = false;
    let mut s = pool.lock();
    loop {
        let picked = if s.threads > s.max_threads {
            None
        } else {
            s.lanes.iter_mut().enumerate().find_map(|(i, lane)| {
                if lane.running < lane.limit {
                    lane.queue.pop_front().map(|job| (i, job))
                } else {
                    None
                }
            })
        };
        let Some((lane, job)) = picked else {
            if used {
                // Drop what the jobs left before this worker counts as gone, so a returned
                // `wait_idle` means it is closed. Unlocked, since closing a decoder can take
                // a while; work queued meanwhile counts on this worker and is picked up next.
                drop(s);
                local = S::default();
                used = false;
                s = pool.lock();
                continue;
            }
            s.threads -= 1;
            pool.inner.changed.notify_all();
            return;
        };
        used = true;
        s.lanes[lane].running += 1;
        drop(s);
        // A panicking job must not leave the counts wrong; the panic message is still
        // printed by the panic hook. Drop worker-local state on panic so a broken decoder is
        // never reused.
        if catch_unwind(AssertUnwindSafe(|| {
            (pool.inner.run)(job, &pool, &mut local)
        }))
        .is_err()
        {
            local = S::default();
        }
        s = pool.lock();
        s.lanes[lane].running -= 1;
        s.tell();
        pool.inner.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    #[test]
    fn runs_everything_then_threads_exit() {
        let done = Arc::new(AtomicUsize::new(0));
        let d = Arc::clone(&done);
        let pool = WorkPool::new("test", 1, move |n: usize, _| {
            d.fetch_add(n, Ordering::SeqCst);
        });
        pool.set_limits(3, &[3]);
        for n in 1..=100 {
            pool.push(0, n, false);
        }
        pool.wait_idle();
        assert_eq!(done.load(Ordering::SeqCst), 5050);
        assert_eq!(pool.threads(), 0);
        assert_eq!(pool.queued(), 0);
    }

    #[test]
    fn paused_lane_holds_jobs_without_threads() {
        let (tx, rx) = mpsc::channel();
        let pool = WorkPool::new("test", 2, move |n: u32, _| tx.send(n).unwrap());
        pool.set_limits(2, &[2, 0]);
        pool.push(1, 7, false);
        pool.push(0, 1, false);
        pool.wait_idle();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![1]);
        assert_eq!(pool.queued(), 1);
        assert_eq!(pool.threads(), 0);
        // Raising the limit runs the parked job.
        pool.set_limits(2, &[2, 1]);
        pool.wait_idle();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![7]);
    }

    #[test]
    fn higher_lanes_go_first_and_jobs_can_be_taken_or_promoted() {
        let (tx, rx) = mpsc::channel();
        let pool = WorkPool::new("test", 2, move |n: u32, _| tx.send(n).unwrap());
        // Queue while paused so the order is decided by lanes, not timing.
        for n in [10, 11, 12] {
            pool.push(1, n, false);
        }
        for n in [1, 2] {
            pool.push(0, n, false);
        }
        assert_eq!(pool.take_where(|&n| n == 11), vec![11]);
        assert_eq!(pool.move_to_front(0, |&n| n == 12), 1);
        pool.set_limits(1, &[1, 1]);
        pool.wait_idle();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![12, 1, 2, 10]);
    }

    #[test]
    fn lowering_lets_running_jobs_finish_and_raising_starts_at_once() {
        let (started, starts) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let pool = WorkPool::new("test", 2, move |n: u32, _| {
            started.send(n).unwrap();
            wait.lock().unwrap().recv().unwrap();
        });
        let next = || starts.recv_timeout(std::time::Duration::from_secs(10));
        pool.set_limits(2, &[2, 0]);
        for n in 1..=4 {
            pool.push(0, n, false);
        }
        assert_eq!([next(), next()].map(Result::unwrap).iter().sum::<u32>(), 3);
        // None may start; the two that run finish.
        pool.set_limits(0, &[0, 0]);
        go.send(()).unwrap();
        go.send(()).unwrap();
        pool.wait_idle();
        assert_eq!((pool.queued(), pool.threads()), (2, 0));
        assert!(starts.try_recv().is_err());
        // One, then a second while the first still runs.
        pool.set_limits(1, &[1, 0]);
        assert_eq!(next().unwrap(), 3);
        assert_eq!(pool.threads(), 1);
        pool.set_limits(2, &[2, 0]);
        assert_eq!(next().unwrap(), 4);
        go.send(()).unwrap();
        go.send(()).unwrap();
        pool.wait_idle();
    }

    #[test]
    fn jobs_are_told_when_their_number_changes() {
        let pool = WorkPool::new("test", 2, |n: u32, _| assert_ne!(n, 3, "on purpose"));
        let (tx, jobs) = mpsc::channel();
        pool.on_jobs(2, move |jobs| tx.send(jobs.to_vec()).unwrap());
        let told = || jobs.try_iter().collect::<Vec<_>>();
        assert_eq!(told(), [[0, 0]]);
        for n in 1..=5 {
            pool.push(1, n, false);
        }
        assert_eq!(told(), [[0, 1], [0, 2]], "a longer queue is no news");
        // Moving is one change, not two.
        pool.move_to_front(0, |&n| n == 5);
        assert_eq!(told(), [[1, 2]]);
        pool.take_where(|&n| n == 1);
        assert_eq!(told(), Vec::<Vec<usize>>::new());
        pool.take_where(|&n| n == 2);
        assert_eq!(told(), [[1, 2]; 0]);
        pool.take_where(|&n| n == 4);
        assert_eq!(told(), [[1, 1]]);
        pool.take_lane(0);
        assert_eq!(told(), [[0, 1]]);
        // The last job crashes: nobody goes on asking for a worker.
        pool.set_limits(1, &[1, 1]);
        pool.wait_idle();
        assert_eq!(told(), [[0, 0]]);
    }

    /// What jobs leave in worker state (an open decoder) is gone once the pool is idle.
    #[test]
    fn worker_state_is_dropped_before_wait_idle_returns() {
        static LIVE: AtomicUsize = AtomicUsize::new(0);
        #[derive(Default)]
        struct Held(bool);
        impl Drop for Held {
            fn drop(&mut self) {
                if self.0 {
                    // Closing takes a moment, which a racing `wait_idle` would miss.
                    std::thread::yield_now();
                    LIVE.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        let pool = WorkPool::new_with_state("test", 1, |_: u32, _, held: &mut Held| {
            if !held.0 {
                held.0 = true;
                LIVE.fetch_add(1, Ordering::SeqCst);
            }
        });
        pool.set_limits(3, &[3]);
        for round in 0..20 {
            for n in 0..10 {
                pool.push(0, n, false);
            }
            pool.wait_idle();
            assert_eq!(LIVE.load(Ordering::SeqCst), 0, "round {round}");
            assert_eq!(pool.threads(), 0);
        }
    }

    #[test]
    fn jobs_can_queue_more_work_and_panics_do_not_wedge_the_pool() {
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        let pool = WorkPool::new("test", 2, move |n: u32, pool: &WorkPool<u32>| {
            if n == 0 {
                panic!("job failed on purpose");
            }
            c.fetch_add(1, Ordering::SeqCst);
            if n < 5 {
                pool.push(1, n + 1, false);
            }
        });
        pool.set_limits(2, &[2, 2]);
        pool.push(0, 0, false);
        pool.push(0, 1, false);
        pool.wait_idle();
        assert_eq!(count.load(Ordering::SeqCst), 5);
        assert_eq!(pool.threads(), 0);
    }
}
