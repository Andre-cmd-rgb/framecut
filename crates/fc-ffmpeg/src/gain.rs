//! Scaling 16-bit pictures by a constant gain, on worker threads that live as long as the
//! writer. They wait on a channel between pictures, so an idle pool costs nothing, and no
//! thread is started per picture.

use std::sync::mpsc::{Receiver, Sender, SyncSender};
use std::thread::JoinHandle;

/// Values per part below which splitting a picture isn't worth a hand-off.
const MIN_PART: usize = 65536;

/// One part of a picture: `len` values from `src` scaled into `dst`.
struct Job {
    src: *const u16,
    dst: *mut u16,
    len: usize,
    gain: u32,
}

// SAFETY: a job points into buffers the caller of `GainPool::apply` keeps alive and doesn't
// touch until every job it sent has reported back (`Pending` waits, also while unwinding);
// parts never overlap.
unsafe impl Send for Job {}

fn scale(src: &[u16], dst: &mut [u16], gain: u32) {
    for (o, &i) in dst.iter_mut().zip(src) {
        *o = ((u32::from(i) * gain + 32768) >> 16) as u16;
    }
}

/// Reports a job done when dropped, so even a panicking worker can't leave the caller
/// waiting.
struct Done<'a>(&'a Sender<()>);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Jobs sent and not yet reported back. Dropping it waits for them, so the buffers they
/// point into outlive them even if the calling thread unwinds before it waits.
struct Pending<'a> {
    done: &'a Receiver<()>,
    jobs: usize,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        for _ in 0..self.jobs {
            // Every sent job reports back, even if its worker panicked (see `Done`); `recv`
            // fails only once every worker has exited.
            if self.done.recv().is_err() {
                break;
            }
        }
    }
}

struct Worker {
    jobs: Option<SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
}

/// Worker threads for [`GainPool::apply`]. The calling thread does one part itself.
pub(crate) struct GainPool {
    workers: Vec<Worker>,
    done: Receiver<()>,
}

impl std::fmt::Debug for GainPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GainPool")
            .field("threads", &self.threads())
            .finish()
    }
}

impl GainPool {
    /// A pool that splits work over `threads` threads in all (at most 8), counting the
    /// caller: `threads - 1` workers are started.
    pub fn new(threads: u16) -> GainPool {
        let (done_tx, done) = std::sync::mpsc::channel();
        let workers = (1..threads.clamp(1, 8))
            .filter_map(|i| {
                let (tx, rx) = std::sync::mpsc::sync_channel::<Job>(1);
                let done_tx = done_tx.clone();
                let thread = std::thread::Builder::new()
                    .name(format!("framecut-gain-{i}"))
                    .spawn(move || {
                        for job in rx {
                            let _done = Done(&done_tx);
                            // SAFETY: see `Job`; the caller waits for `_done` before it
                            // reuses or frees either buffer.
                            let (src, dst) = unsafe {
                                (
                                    std::slice::from_raw_parts(job.src, job.len),
                                    std::slice::from_raw_parts_mut(job.dst, job.len),
                                )
                            };
                            scale(src, dst, job.gain);
                        }
                    })
                    .ok()?;
                Some(Worker {
                    jobs: Some(tx),
                    thread: Some(thread),
                })
            })
            .collect();
        GainPool { workers, done }
    }

    /// Threads that share the work, including the caller.
    pub fn threads(&self) -> usize {
        self.workers.len() + 1
    }

    /// `dst = src * gain / 65536`, rounded to nearest; `dst` is resized to fit. The result
    /// doesn't depend on how the work was split.
    pub fn apply(&self, src: &[u16], dst: &mut Vec<u16>, gain: u32) {
        dst.resize(src.len(), 0);
        let parts = self.threads().min(src.len() / MIN_PART + 1);
        let chunk = src.len().div_ceil(parts.max(1)).next_multiple_of(4).max(4);
        let mut src_parts = src.chunks(chunk);
        let mut dst_parts = dst.chunks_mut(chunk);
        let (Some(own_src), Some(own_dst)) = (src_parts.next(), dst_parts.next()) else {
            return;
        };
        let mut pending = Pending {
            done: &self.done,
            jobs: 0,
        };
        for ((s, d), w) in src_parts.zip(dst_parts).zip(&self.workers) {
            let job = Job {
                src: s.as_ptr(),
                dst: d.as_mut_ptr(),
                len: s.len(),
                gain,
            };
            match w.jobs.as_ref().map(|tx| tx.send(job)) {
                Some(Ok(())) => pending.jobs += 1,
                // A worker that's gone: do its part here.
                _ => scale(s, d, gain),
            }
        }
        scale(own_src, own_dst, gain);
        // Waits for the workers' parts.
        drop(pending);
    }
}

impl Drop for GainPool {
    fn drop(&mut self) {
        // Closing the job channels ends the workers' loops.
        for w in &mut self.workers {
            w.jobs = None;
        }
        for w in &mut self.workers {
            if let Some(t) = w.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(src: &[u16], gain: u32) -> Vec<u16> {
        src.iter()
            .map(|&i| ((u32::from(i) * gain + 32768) >> 16) as u16)
            .collect()
    }

    #[test]
    fn every_split_gives_the_same_values() {
        let gain = (65280u64 * 65536 / 65535) as u32;
        // Every 16-bit value, then a picture-sized buffer with a pattern, then odd sizes.
        let all: Vec<u16> = (0..=u16::MAX).collect();
        let big: Vec<u16> = (0..1_000_003u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 16) as u16)
            .collect();
        for threads in [1, 2, 3, 8, 16] {
            let pool = GainPool::new(threads);
            assert_eq!(pool.threads(), usize::from(threads.clamp(1, 8)));
            let mut out = Vec::new();
            for src in [&all[..], &big[..], &big[..5], &[][..]] {
                pool.apply(src, &mut out, gain);
                assert_eq!(
                    out,
                    reference(src, gain),
                    "{threads} threads, {}",
                    src.len()
                );
            }
            // Reused buffers shrink and grow as needed.
            pool.apply(&big, &mut out, gain);
            pool.apply(&all, &mut out, gain);
            assert_eq!(out, reference(&all, gain));
        }
        // Unity gain changes nothing.
        let pool = GainPool::new(4);
        let mut out = Vec::new();
        pool.apply(&all, &mut out, 1 << 16);
        assert_eq!(out, all);
    }

    #[test]
    fn an_unwinding_caller_still_waits_for_its_jobs() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, rx) = std::sync::mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let worker = {
            let finished = finished.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(100));
                finished.store(true, Ordering::SeqCst);
                let _done = Done(&tx);
            })
        };
        fn fail(_pending: Pending<'_>) {
            panic!("the caller fails between sending and waiting");
        }
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fail(Pending { done: &rx, jobs: 1 })
        }));
        assert!(unwound.is_err());
        assert!(
            finished.load(Ordering::SeqCst),
            "unwinding went on before the job reported back"
        );
        worker.join().unwrap();
    }
}
