//! The sample ring between the feeding thread and the device callback.
//!
//! A single-producer, single-consumer ring of interleaved `f32` frames, with one thing a
//! general ring doesn't offer: the producer can take back every frame the consumer hasn't
//! claimed yet ([`RingWriter::retract`]). A seek uses that to drop the queued audio at once,
//! even while the device is paused and its callback doesn't run, so the new audio has the
//! whole ring.
//!
//! Positions count frames since the ring was made. The consumer's claim and the producer's
//! tail live together in one atomic word (modulo 2^24 each), with a count of retractions, so
//! a claim and a retraction can't interleave: whichever compare-and-swap lands first wins and
//! the other sees it. The count makes every retraction change the word for good: after
//! taking frames back and writing as many new ones, claim and tail are where they were, and
//! a consumer that looked before must not claim the new frames as if they were the ones it
//! saw (the commands it read with them describe the old audio). The consumer reads only
//! frames it has claimed and not yet released; the producer writes only frames past its tail
//! and before the released position plus the capacity. The two regions never overlap, so the
//! samples themselves need no atomics.

use std::cell::UnsafeCell;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Bits of each position in the shared word; the retraction count takes the rest (16).
const POS_BITS: u32 = 24;
const POS_MASK: u64 = (1 << POS_BITS) - 1;

/// The largest ring, well below 2^24 frames: 87 s at 48 kHz.
pub(crate) const MAX_FRAMES: usize = 1 << 22;

struct Ring {
    samples: Box<[UnsafeCell<f32>]>,
    channels: usize,
    /// Frames.
    capacity: u64,
    /// The retraction count (top 16 bits), the consumer's claim and the producer's tail
    /// (24 bits each).
    word: AtomicU64,
    /// The position (modulo 2^32) up to which the consumer has finished reading.
    released: AtomicU32,
}

// SAFETY: the producer writes only frames in `[tail, released + capacity)` and the consumer
// reads only frames in `[released, claim)`; `claim <= tail` always holds, so no frame is
// written and read at once. The word's Release/Acquire pairs order the frames' contents
// (writes before publish, reads after claim), and `released` orders reads before reuse.
unsafe impl Sync for Ring {}

/// The shared word's fields: retractions so far, claim and tail, each modulo its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Word {
    retractions: u64,
    claim: u64,
    tail: u64,
}

impl Word {
    fn pack(self) -> u64 {
        (self.retractions << (2 * POS_BITS))
            | ((self.claim & POS_MASK) << POS_BITS)
            | (self.tail & POS_MASK)
    }

    fn unpack(word: u64) -> Word {
        Word {
            retractions: word >> (2 * POS_BITS),
            claim: (word >> POS_BITS) & POS_MASK,
            tail: word & POS_MASK,
        }
    }

    /// Frames claimable: from the claim to the tail.
    fn queued(self) -> u64 {
        self.tail.wrapping_sub(self.claim) & POS_MASK
    }
}

impl Ring {
    fn base(&self) -> *mut f32 {
        UnsafeCell::raw_get(self.samples.as_ptr())
    }

    /// Sample index of frame position `pos`.
    fn index(&self, pos: u64) -> usize {
        (pos % self.capacity) as usize * self.channels
    }
}

/// A ring of `capacity_frames` interleaved frames of `channels` samples.
pub(crate) fn ring(capacity_frames: usize, channels: usize) -> (RingWriter, RingReader) {
    assert!(channels > 0, "a ring needs at least one channel");
    let capacity = capacity_frames.clamp(1, MAX_FRAMES);
    let samples = (0..capacity * channels)
        .map(|_| UnsafeCell::new(0.0))
        .collect();
    let ring = Arc::new(Ring {
        samples,
        channels,
        capacity: capacity as u64,
        word: AtomicU64::new(0),
        released: AtomicU32::new(0),
    });
    (
        RingWriter {
            ring: Arc::clone(&ring),
            tail: 0,
        },
        RingReader { ring, claim: 0 },
    )
}

/// The producer's side.
pub(crate) struct RingWriter {
    ring: Arc<Ring>,
    /// Position after the last frame written.
    tail: u64,
}

impl fmt::Debug for RingWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingWriter")
            .field("tail", &self.tail)
            .field("queued", &self.queued())
            .field("space", &self.space())
            .finish()
    }
}

impl RingWriter {
    pub(crate) fn capacity(&self) -> usize {
        self.ring.capacity as usize
    }

    /// Position after the last frame written.
    pub(crate) fn tail(&self) -> u64 {
        self.tail
    }

    /// Frames written and not yet claimed by the consumer.
    pub(crate) fn queued(&self) -> usize {
        Word::unpack(self.ring.word.load(Ordering::Acquire)).queued() as usize
    }

    /// Frames that can be written now.
    pub(crate) fn space(&self) -> usize {
        let released = self.ring.released.load(Ordering::Acquire);
        let used = (self.tail as u32).wrapping_sub(released);
        (self.ring.capacity - u64::from(used)) as usize
    }

    /// Writes as many whole frames of `samples` as fit and makes them visible to the
    /// consumer. Returns the frames written.
    pub(crate) fn write(&mut self, samples: &[f32]) -> usize {
        let n = self.stage(samples);
        self.publish(n as u64);
        n
    }

    /// Writes up to `frames` frames of silence, visible to the consumer. Returns the frames
    /// written.
    pub(crate) fn write_silence(&mut self, frames: usize) -> usize {
        let n = frames.min(self.space());
        let ring = &*self.ring;
        let mut pos = self.tail;
        let mut left = n;
        while left > 0 {
            let at = ring.index(pos);
            let run = left.min(ring.capacity as usize - at / ring.channels);
            // SAFETY: frames `[tail, tail + n)` are past the tail and within the space, so
            // the consumer doesn't read them (see `Ring`'s Sync impl).
            unsafe { std::ptr::write_bytes(ring.base().add(at), 0, run * ring.channels) };
            pos += run as u64;
            left -= run;
        }
        self.publish(n as u64);
        n
    }

    /// Copies as many whole frames of `samples` as fit after the tail, without making them
    /// visible. Returns the frames copied; [`RingWriter::publish`] makes them visible.
    fn stage(&mut self, samples: &[f32]) -> usize {
        let ring = &*self.ring;
        let n = (samples.len() / ring.channels).min(self.space());
        let mut pos = self.tail;
        let mut src = &samples[..n * ring.channels];
        while !src.is_empty() {
            let at = ring.index(pos);
            let run = (src.len() / ring.channels).min(ring.capacity as usize - at / ring.channels);
            let (now, rest) = src.split_at(run * ring.channels);
            // SAFETY: as in `write_silence`; `now` is caller memory, not the ring's.
            unsafe { std::ptr::copy_nonoverlapping(now.as_ptr(), ring.base().add(at), now.len()) };
            pos += run as u64;
            src = rest;
        }
        n
    }

    /// Moves the tail past `frames` staged frames, so the consumer can claim them.
    fn publish(&mut self, frames: u64) {
        if frames == 0 {
            return;
        }
        let word = &self.ring.word;
        let mut current = word.load(Ordering::Relaxed);
        loop {
            let w = Word::unpack(current);
            debug_assert_eq!(w.tail, self.tail & POS_MASK);
            let next = Word {
                tail: w.tail + frames,
                ..w
            }
            .pack();
            match word.compare_exchange_weak(current, next, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.tail += frames;
    }

    /// Takes back every frame the consumer hasn't claimed. Returns the new tail: the
    /// position of the next frame the consumer will claim. Counted in the shared word even
    /// when nothing was queued, so a consumer's [`Snapshot`] from before can't be claimed.
    pub(crate) fn retract(&mut self) -> u64 {
        let word = &self.ring.word;
        let mut current = word.load(Ordering::Acquire);
        loop {
            let w = Word::unpack(current);
            debug_assert_eq!(w.tail, self.tail & POS_MASK);
            let next = Word {
                retractions: w.retractions + 1,
                claim: w.claim,
                tail: w.claim,
            }
            .pack();
            match word.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    self.tail -= w.queued();
                    return self.tail;
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// What the ring held at one instant, from the consumer's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot {
    word: u64,
    /// Position of the next frame to claim.
    pub(crate) claim: u64,
    /// Position after the last frame the consumer may claim.
    pub(crate) tail: u64,
}

/// The consumer's side.
pub(crate) struct RingReader {
    ring: Arc<Ring>,
    /// Position after the last frame claimed.
    claim: u64,
}

impl fmt::Debug for RingReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingReader")
            .field("claim", &self.claim)
            .finish()
    }
}

impl RingReader {
    /// What the ring holds now. Frames up to its tail are readable once claimed.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let word = self.ring.word.load(Ordering::Acquire);
        let w = Word::unpack(word);
        debug_assert_eq!(w.claim, self.claim & POS_MASK);
        Snapshot {
            word,
            claim: self.claim,
            tail: self.claim + w.queued(),
        }
    }

    /// Claims the next `frames` frames if the ring is still exactly as in `snap` (the
    /// producer neither wrote nor took anything back since, not even to write the same
    /// number of frames again). Returns whether it did.
    pub(crate) fn claim(&mut self, snap: Snapshot, frames: u64) -> bool {
        debug_assert!(snap.claim == self.claim && frames <= snap.tail - snap.claim);
        if frames == 0 {
            return true;
        }
        let w = Word::unpack(snap.word);
        let next = Word {
            claim: w.claim + frames,
            ..w
        }
        .pack();
        let claimed = self
            .ring
            .word
            .compare_exchange(snap.word, next, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        if claimed {
            self.claim += frames;
        }
        claimed
    }

    /// Frames `[from, from + frames)`, claimed and not yet released, as up to two slices.
    pub(crate) fn claimed(&self, from: u64, frames: usize) -> (&[f32], &[f32]) {
        let ring = &*self.ring;
        let released = ring.released.load(Ordering::Relaxed);
        debug_assert!(from + frames as u64 <= self.claim);
        debug_assert!(
            (from as u32).wrapping_sub(released) <= (self.claim as u32).wrapping_sub(released)
        );
        let at = ring.index(from);
        let first = frames.min(ring.capacity as usize - at / ring.channels);
        // SAFETY: the frames are claimed and not released, so the producer doesn't write
        // them until `release`, which takes `&mut self` and so ends these borrows first.
        unsafe {
            (
                std::slice::from_raw_parts(ring.base().add(at), first * ring.channels),
                std::slice::from_raw_parts(ring.base(), (frames - first) * ring.channels),
            )
        }
    }

    /// Hands every claimed frame back to the producer for reuse.
    pub(crate) fn release(&mut self) {
        self.ring
            .released
            .store(self.claim as u32, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(first: u32, n: u32) -> Vec<f32> {
        (first..first + n)
            .flat_map(|f| [f as f32, -(f as f32)])
            .collect()
    }

    fn read(reader: &mut RingReader, max: u64) -> Vec<f32> {
        let snap = reader.snapshot();
        let n = max.min(snap.tail - snap.claim);
        assert!(reader.claim(snap, n));
        let (a, b) = reader.claimed(snap.claim, n as usize);
        let out = [a, b].concat();
        reader.release();
        out
    }

    #[test]
    fn wraps_and_keeps_order() {
        let (mut w, mut r) = ring(5, 2);
        assert_eq!(w.write(&frames(0, 4)), 4);
        assert_eq!(w.space(), 1);
        assert_eq!(read(&mut r, 3), frames(0, 3));
        // Three frames: one at the end of the buffer, two wrapped to its start.
        assert_eq!(w.write(&frames(4, 9)), 4);
        assert_eq!(w.queued(), 5);
        assert_eq!(read(&mut r, 10), frames(3, 5));
        assert_eq!(w.write_silence(2), 2);
        assert_eq!(read(&mut r, 10), vec![0.0; 4]);
        assert_eq!(w.tail(), 10);
    }

    #[test]
    fn retract_takes_back_only_unclaimed_frames() {
        let (mut w, mut r) = ring(8, 2);
        w.write(&frames(0, 6));
        let snap = r.snapshot();
        assert!(r.claim(snap, 2));
        // Two frames are claimed (the device is reading them); four are taken back.
        assert_eq!(w.retract(), 2);
        assert_eq!(w.queued(), 0);
        // The claimed frames are intact, and not yet free: six frames of space.
        let (a, b) = r.claimed(0, 2);
        assert_eq!(a, &frames(0, 2)[..]);
        assert!(b.is_empty());
        assert_eq!(w.space(), 6);
        r.release();
        assert_eq!(w.space(), 8);
        // New frames continue at position 2.
        w.write(&frames(100, 3));
        assert_eq!(read(&mut r, 10), frames(100, 3));
    }

    #[test]
    fn a_claim_fails_after_the_producer_changed_the_ring() {
        let (mut w, mut r) = ring(8, 1);
        w.write(&[1.0, 2.0]);
        let snap = r.snapshot();
        w.write(&[3.0]);
        assert!(!r.claim(snap, 1), "the tail moved");
        let snap = r.snapshot();
        w.retract();
        assert!(!r.claim(snap, 1), "the frames were taken back");
        let snap = r.snapshot();
        assert_eq!(snap.tail, snap.claim);
        assert!(r.claim(snap, 0));
    }

    #[test]
    fn a_claim_fails_after_a_retraction_and_a_refill_to_the_same_tail() {
        // A flush takes the queued frames back and the feeder writes as many new ones before
        // the device's period claims: the claim and the tail are back where the period saw
        // them, but the frames are other audio, which the commands it read don't describe.
        let (mut w, mut r) = ring(8, 1);
        w.write(&[1.0, 2.0, 3.0]);
        let snap = r.snapshot();
        assert_eq!(w.retract(), 0);
        assert_eq!(w.write(&[7.0, 8.0, 9.0]), 3);
        let now = r.snapshot();
        assert_eq!((now.claim, now.tail), (snap.claim, snap.tail));
        assert!(!r.claim(snap, 2), "the frames were taken back in between");
        // A fresh look claims the new frames.
        assert!(r.claim(now, 2));
        let (a, b) = r.claimed(0, 2);
        assert_eq!(a, &[7.0f32, 8.0][..]);
        assert!(b.is_empty());
        // Even a retraction of nothing voids an earlier look.
        let (mut w, r) = ring(8, 1);
        let snap = r.snapshot();
        w.retract();
        assert_ne!(r.snapshot(), snap);
    }

    #[test]
    fn the_retraction_count_wraps_without_disturbing_positions() {
        let (mut w, mut r) = ring(4, 1);
        // More retractions than the count holds, each between two frames written.
        for k in 0..(1u32 << 16) + 3 {
            assert_eq!(w.write(&[k as f32]), 1);
            assert_eq!(w.retract(), u64::from(k));
            assert_eq!(w.write(&[k as f32 + 0.5]), 1);
            assert_eq!(read(&mut r, 4), vec![k as f32 + 0.5]);
        }
        assert_eq!(w.space(), 4);
        assert_eq!(w.queued(), 0);
    }

    #[test]
    fn positions_survive_wraparound() {
        let (mut w, mut r) = ring(4, 1);
        // Start both sides just below 2^32: the word's positions wrap at 2^24 and the
        // released position at 2^32, both within these twenty frames.
        let start = u64::from(u32::MAX) - 2;
        w.tail = start;
        r.claim = start;
        let word = Word {
            retractions: 0,
            claim: start,
            tail: start,
        };
        w.ring.word.store(word.pack(), Ordering::Relaxed);
        w.ring.released.store(start as u32, Ordering::Relaxed);
        for k in 0..10u32 {
            if k == 1 {
                // Two frames on both sides of the wrap, taken back.
                assert_eq!(w.write(&[-1.0, -2.0]), 2);
                assert_eq!(w.queued(), 2);
                assert_eq!(w.retract(), start + 2);
                assert_eq!(w.space(), 4);
            }
            assert_eq!(w.write(&[k as f32, k as f32 + 0.5]), 2);
            assert_eq!(read(&mut r, 2), vec![k as f32, k as f32 + 0.5]);
        }
        assert_eq!(w.tail(), start + 20);
        assert_eq!(w.space(), 4);
    }

    #[test]
    fn the_word_packs_its_fields_apart() {
        let w = Word {
            retractions: 0xbeef,
            claim: POS_MASK,
            tail: 5,
        };
        assert_eq!(Word::unpack(w.pack()), w);
        assert_eq!(w.queued(), 6, "the tail wrapped past the claim");
        // Positions and the count wrap within their own bits.
        let over = Word {
            retractions: 1 << 16,
            claim: POS_MASK + 3,
            tail: 1 << 40,
        };
        assert_eq!(
            Word::unpack(over.pack()),
            Word {
                retractions: 0,
                claim: 2,
                tail: 0
            }
        );
    }
}
