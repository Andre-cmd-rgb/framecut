//! Reusable slots passed between two threads: a producer fills free slots and sends them on,
//! a consumer uses them and hands them back. Nothing is allocated or freed after the slots
//! are made, nothing waits on a lock, and neither side polls.
//!
//! Playback's audio producer resolves and decodes ahead into slots (prepared sample windows,
//! tagged with their seek generation); the feeder mixes from ready slots and recycles them,
//! stale ones included, without ever dropping one. Two wait-free rings carry them: free
//! slots one way, ready slots the other. Every slot is always in exactly one ring or held
//! by one side, so neither ring can overflow.
//!
//! ```
//! use fc_audio::SlotRing;
//!
//! // Four buffers of 960 stereo frames, made once.
//! let (mut producer, mut consumer) = SlotRing::new((0..4).map(|_| vec![0.0f32; 1920])).split();
//! let mut slot = producer.take().expect("a free slot");
//! slot.fill(0.5);
//! producer.send(slot).unwrap();
//! let slot = consumer.recv().expect("a ready slot");
//! assert_eq!(slot[0], 0.5);
//! consumer.recycle(slot).unwrap();
//! assert_eq!(producer.free(), 4);
//! ```
//!
//! # Waking
//!
//! A side that finds nothing can ask to be told: [`SlotProducer::take_or_notify`] and
//! [`SlotConsumer::recv_or_notify`] return `None` after arranging for the other side's next
//! hand-over to call the notifier given to [`SlotRing::on_free`] or [`SlotRing::on_ready`]
//! once, on that side's thread. The notifier only wakes the waiting thread (unpark it, or
//! send it a message); it runs where the slot was handed over, so it must not block. No
//! hand-over is missed: a side arms its request, then looks again before it sleeps.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering, fence};

use rtrb::{Consumer, Producer, RingBuffer};

/// Called when the side that asked can go on. Must be quick and must not block.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// Slots to share between a producer and a consumer, with optional wake-ups. Make them
/// once, then [`split`](SlotRing::split).
pub struct SlotRing<T> {
    slots: Vec<T>,
    on_free: Option<Notify>,
    on_ready: Option<Notify>,
}

impl<T> fmt::Debug for SlotRing<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlotRing")
            .field("slots", &self.slots.len())
            .field("on_free", &self.on_free.is_some())
            .field("on_ready", &self.on_ready.is_some())
            .finish()
    }
}

impl<T: Send> SlotRing<T> {
    /// The slots, all free to start with.
    pub fn new(slots: impl IntoIterator<Item = T>) -> SlotRing<T> {
        SlotRing {
            slots: slots.into_iter().collect(),
            on_free: None,
            on_ready: None,
        }
    }

    /// Wakes the producer after [`SlotProducer::take_or_notify`] found no free slot: called
    /// on the consumer's thread when it next recycles one.
    pub fn on_free(self, notify: impl Fn() + Send + Sync + 'static) -> SlotRing<T> {
        SlotRing {
            on_free: Some(Arc::new(notify)),
            ..self
        }
    }

    /// Wakes the consumer after [`SlotConsumer::recv_or_notify`] found no ready slot: called
    /// on the producer's thread when it next sends one.
    pub fn on_ready(self, notify: impl Fn() + Send + Sync + 'static) -> SlotRing<T> {
        SlotRing {
            on_ready: Some(Arc::new(notify)),
            ..self
        }
    }

    /// The producer's and the consumer's ends.
    pub fn split(self) -> (SlotProducer<T>, SlotConsumer<T>) {
        let total = self.slots.len();
        let (mut free_tx, free_rx) = RingBuffer::new(total.max(1));
        let (ready_tx, ready_rx) = RingBuffer::new(total.max(1));
        for slot in self.slots {
            // Room for every slot by construction.
            if free_tx.push(slot).is_err() {
                unreachable!("the free ring holds every slot");
            }
        }
        let wants_free = Arc::new(Wake::new(self.on_free));
        let wants_ready = Arc::new(Wake::new(self.on_ready));
        (
            SlotProducer {
                free: free_rx,
                ready: ready_tx,
                wants_free: Arc::clone(&wants_free),
                wants_ready: Arc::clone(&wants_ready),
                total,
            },
            SlotConsumer {
                ready: ready_rx,
                free: free_tx,
                wants_free,
                wants_ready,
                total,
            },
        )
    }
}

/// One direction's wake-up: armed by the side that found nothing, fired by the other.
struct Wake {
    armed: AtomicBool,
    notify: Option<Notify>,
}

impl Wake {
    fn new(notify: Option<Notify>) -> Wake {
        Wake {
            armed: AtomicBool::new(false),
            notify,
        }
    }

    /// Arms the wake-up. The caller looks again afterwards, so a hand-over that came just
    /// before is seen, and one that comes after fires it.
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::Relaxed);
    }

    /// After a hand-over: wakes the other side if it asked.
    fn fire(&self) {
        fence(Ordering::SeqCst);
        if self.armed.swap(false, Ordering::SeqCst)
            && let Some(notify) = &self.notify
        {
            notify();
        }
    }
}

/// The producer's end: takes free slots, sends filled ones.
pub struct SlotProducer<T> {
    free: Consumer<T>,
    ready: Producer<T>,
    wants_free: Arc<Wake>,
    wants_ready: Arc<Wake>,
    total: usize,
}

impl<T> fmt::Debug for SlotProducer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlotProducer")
            .field("free", &self.free())
            .field("total", &self.total)
            .finish()
    }
}

impl<T> SlotProducer<T> {
    /// A free slot to fill, if one is back.
    pub fn take(&mut self) -> Option<T> {
        self.free.pop().ok()
    }

    /// A free slot, or `None` after arranging for the notifier given to
    /// [`SlotRing::on_free`] to run when the consumer next recycles one.
    pub fn take_or_notify(&mut self) -> Option<T> {
        if let Some(slot) = self.take() {
            return Some(slot);
        }
        self.wants_free.arm();
        let slot = self.take();
        if slot.is_some() {
            self.wants_free.disarm();
        }
        slot
    }

    /// Hands a filled slot to the consumer. Fails, giving the slot back, only if it is not
    /// one of this ring's (there would be more slots than the ring holds).
    pub fn send(&mut self, slot: T) -> Result<(), T> {
        self.ready
            .push(slot)
            .map_err(|rtrb::PushError::Full(slot)| slot)?;
        self.wants_ready.fire();
        Ok(())
    }

    /// Free slots waiting to be taken.
    pub fn free(&self) -> usize {
        self.free.slots()
    }

    /// Slots in all.
    pub fn total(&self) -> usize {
        self.total
    }
}

/// The consumer's end: receives ready slots, recycles them.
pub struct SlotConsumer<T> {
    ready: Consumer<T>,
    free: Producer<T>,
    wants_free: Arc<Wake>,
    wants_ready: Arc<Wake>,
    total: usize,
}

impl<T> fmt::Debug for SlotConsumer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlotConsumer")
            .field("ready", &self.ready())
            .field("total", &self.total)
            .finish()
    }
}

impl<T> SlotConsumer<T> {
    /// The oldest ready slot, if any.
    pub fn recv(&mut self) -> Option<T> {
        self.ready.pop().ok()
    }

    /// The oldest ready slot, left in place.
    pub fn peek(&self) -> Option<&T> {
        self.ready.peek().ok()
    }

    /// A ready slot, or `None` after arranging for the notifier given to
    /// [`SlotRing::on_ready`] to run when the producer next sends one.
    pub fn recv_or_notify(&mut self) -> Option<T> {
        if let Some(slot) = self.recv() {
            return Some(slot);
        }
        self.wants_ready.arm();
        let slot = self.recv();
        if slot.is_some() {
            self.wants_ready.disarm();
        }
        slot
    }

    /// Hands a used (or stale) slot back to the producer, for reuse. Fails, giving the slot
    /// back, only if it is not one of this ring's.
    pub fn recycle(&mut self, slot: T) -> Result<(), T> {
        self.free
            .push(slot)
            .map_err(|rtrb::PushError::Full(slot)| slot)?;
        self.wants_free.fire();
        Ok(())
    }

    /// Ready slots waiting.
    pub fn ready(&self) -> usize {
        self.ready.slots()
    }

    /// Slots in all.
    pub fn total(&self) -> usize {
        self.total
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn slots_go_round_in_order_and_none_is_lost() {
        let (mut p, mut c) = SlotRing::new((0..3).map(|i| vec![i; 4])).split();
        assert_eq!((p.free(), p.total(), c.ready()), (3, 3, 0));
        let a = p.take().unwrap();
        let b = p.take().unwrap();
        p.send(b).unwrap();
        p.send(a).unwrap();
        assert_eq!(c.peek().map(|s| s[0]), Some(1));
        let b = c.recv().unwrap();
        assert_eq!(b[0], 1);
        let a = c.recv().unwrap();
        assert_eq!(a[0], 0);
        assert!(c.recv().is_none());
        c.recycle(a).unwrap();
        c.recycle(b).unwrap();
        assert_eq!(p.free(), 3);
        // Every slot sent at once fills the ready ring; a foreign one doesn't fit.
        while let Some(s) = p.take() {
            p.send(s).unwrap();
        }
        assert_eq!(c.ready(), 3);
        assert_eq!(p.send(vec![9; 4]), Err(vec![9; 4]));
        let order: Vec<i32> = std::iter::from_fn(|| c.recv()).map(|s| s[0]).collect();
        assert_eq!(order, [2, 0, 1]);
    }

    #[test]
    fn a_waiting_side_is_notified_once() {
        let freed = Arc::new(AtomicUsize::new(0));
        let readied = Arc::new(AtomicUsize::new(0));
        let (mut p, mut c) = SlotRing::new([1u32])
            .on_free({
                let freed = freed.clone();
                move || {
                    freed.fetch_add(1, Ordering::SeqCst);
                }
            })
            .on_ready({
                let readied = readied.clone();
                move || {
                    readied.fetch_add(1, Ordering::SeqCst);
                }
            })
            .split();
        // Nothing ready: the consumer asks to be told.
        assert!(c.recv_or_notify().is_none());
        let slot = p.take_or_notify().unwrap();
        p.send(slot).unwrap();
        assert_eq!(readied.load(Ordering::SeqCst), 1);
        // Nobody asked: no call.
        let slot = c.recv().unwrap();
        assert!(p.take_or_notify().is_none());
        c.recycle(slot).unwrap();
        assert_eq!(freed.load(Ordering::SeqCst), 1);
        let slot = p.take().unwrap();
        p.send(slot).unwrap();
        assert_eq!(readied.load(Ordering::SeqCst), 1);
        let slot = c.recv().unwrap();
        c.recycle(slot).unwrap();
        assert_eq!(freed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn threads_parked_on_notifications_never_miss_one() {
        // A producer and a consumer that sleep (park) whenever they find nothing and are
        // woken only by the other side's notifier. A lost wake-up would leave one of them
        // asleep until its two-second safety timeout, which the test counts.
        const ROUNDS: u64 = 20_000;
        const NAP: Duration = Duration::from_secs(2);
        let park = || {
            let slept = Instant::now();
            std::thread::park_timeout(NAP);
            slept.elapsed() >= NAP
        };
        let producer_thread = Arc::new(std::sync::OnceLock::<std::thread::Thread>::new());
        let consumer_thread = Arc::new(std::sync::OnceLock::<std::thread::Thread>::new());
        let (mut p, mut c) = SlotRing::new((0..2).map(|_| 0u64))
            .on_free({
                let t = producer_thread.clone();
                move || {
                    if let Some(t) = t.get() {
                        t.unpark();
                    }
                }
            })
            .on_ready({
                let t = consumer_thread.clone();
                move || {
                    if let Some(t) = t.get() {
                        t.unpark();
                    }
                }
            })
            .split();
        let consumer = std::thread::spawn({
            let me = consumer_thread.clone();
            move || {
                me.set(std::thread::current()).unwrap();
                let (mut expected, mut missed) = (0, 0);
                while expected < ROUNDS {
                    match c.recv_or_notify() {
                        Some(v) => {
                            assert_eq!(v, expected);
                            expected += 1;
                            c.recycle(v).unwrap();
                        }
                        None => missed += u32::from(park()),
                    }
                }
                missed
            }
        });
        producer_thread.set(std::thread::current()).unwrap();
        let (mut next, mut missed) = (0, 0);
        while next < ROUNDS {
            // The slot's old value doesn't matter: it is overwritten with the next number.
            if p.take_or_notify().is_some() {
                p.send(next).unwrap();
                next += 1;
            } else {
                missed += u32::from(park());
            }
        }
        assert_eq!(missed, 0, "the producer slept through a wake-up");
        assert_eq!(
            consumer.join().unwrap(),
            0,
            "the consumer slept through a wake-up"
        );
    }
}
