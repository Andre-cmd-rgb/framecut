//! The mix kernel and slot rings allocate nothing once warmed up, counted by a global
//! allocator; and how fast the kernel mixes (an ignored test, for release builds):
//!
//! ```text
//! cargo test --release -p fc-audio --test kernel -- --ignored --nocapture
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::{Duration, Instant};

use fc_audio::{Envelope, Mix, MixInput, MixPart, Ramp, SlotRing, limit, mix};
use fc_core::{Time, TimeBase};
use fc_media::{AudioBlock, AudioFormat};

/// Counts allocations and frees per thread, so tests running side by side don't see each
/// other's.
struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
    static FREES: Cell<u64> = const { Cell::new(0) };
}

fn bump(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    let _ = counter.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: forwards every call to the system allocator unchanged; counting touches only
// const-initialized thread locals without destructors, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump(&ALLOCS);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump(&ALLOCS);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump(&ALLOCS);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        bump(&FREES);
        // SAFETY: the caller's contract is passed on.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Allocations and frees `f` made on this thread.
fn counted(f: impl FnOnce()) -> (u64, u64) {
    let (a, d) = (ALLOCS.with(Cell::get), FREES.with(Cell::get));
    f();
    (ALLOCS.with(Cell::get) - a, FREES.with(Cell::get) - d)
}

const STEREO: AudioFormat = AudioFormat::STEREO_48K;
/// 20 ms at 48 kHz: the block playback mixes.
const BLOCK: usize = 960;

fn at(frame: usize) -> Time {
    Time::from_ticks(frame as i64, TimeBase::new(1, 48_000))
}

/// `n` frames of a quiet stereo signal, different per source.
fn source(seed: usize, frames: usize) -> Vec<f32> {
    (0..frames * 2)
        .map(|i| 0.1 * (((i + seed * 7919) % 997) as f32 / 997.0 - 0.5))
        .collect()
}

/// The envelopes of `parts` sources over `frames`: alternately rising and falling across
/// the whole span when `ramping` (every frame evaluates a curve), else constant gains. Each
/// part also has a heard range.
fn envelopes(parts: usize, frames: usize, ramping: bool) -> Vec<(Envelope, std::ops::Range<Time>)> {
    let whole = Ramp {
        start: Time::ZERO,
        end: at(frames),
    };
    (0..parts)
        .map(|p| {
            let env = match (ramping, p % 2) {
                (false, _) => Envelope::constant(0.5 + p as f32 * 0.05),
                (true, 0) => Envelope {
                    gain: 0.8,
                    rise: Some(whole),
                    fall: None,
                },
                (true, _) => Envelope {
                    gain: 0.8,
                    rise: None,
                    fall: Some(whole),
                },
            };
            (env, Time::ZERO..at(frames))
        })
        .collect()
}

/// Mixes `blocks` blocks of `parts` sources into `out`, block after block.
fn mix_blocks(
    out: &mut [f32],
    sources: &[Vec<f32>],
    envs: &[(Envelope, std::ops::Range<Time>)],
    blocks: usize,
) {
    for b in 0..blocks {
        let start = at(b * BLOCK);
        let mut mix = Mix::new(out, STEREO, start).unwrap();
        for (src, (env, heard)) in sources.iter().zip(envs) {
            let window = &src[b * BLOCK * 2..(b + 1) * BLOCK * 2];
            mix.add(
                &MixPart::new(window, start)
                    .heard(heard.clone())
                    .envelope(*env),
            )
            .unwrap();
        }
        black_box(mix.finish());
    }
}

#[test]
fn mixing_allocates_nothing() {
    const BLOCKS: usize = 50;
    for ramping in [false, true] {
        let sources: Vec<Vec<f32>> = (0..8).map(|s| source(s, BLOCKS * BLOCK)).collect();
        let envs = envelopes(8, BLOCKS * BLOCK, ramping);
        let mut out = vec![0.0f32; BLOCK * 2];
        let (allocs, frees) = counted(|| mix_blocks(&mut out, &sources, &envs, BLOCKS));
        assert_eq!((allocs, frees), (0, 0), "ramping: {ramping}");
    }

    // Whole blocks through `mix`, and the limiter on its own, on loud audio too.
    let blocks: Vec<AudioBlock> = (0..4)
        .map(|s| AudioBlock {
            stream: s,
            start: at(s as usize * 100),
            format: STEREO,
            samples: source(s as usize, BLOCK)
                .into_iter()
                .map(|x| x * 20.0)
                .collect(),
        })
        .collect();
    let inputs: Vec<MixInput<'_>> = blocks
        .iter()
        .map(|block| MixInput { block, gain: 0.9 })
        .collect();
    let mut out = vec![0.0f32; BLOCK * 2];
    let mut loud = vec![f32::NAN; BLOCK * 2];
    let (allocs, frees) = counted(|| {
        for _ in 0..10 {
            black_box(mix(&mut out, STEREO, Time::ZERO, &inputs).unwrap());
            black_box(limit(&mut loud));
        }
    });
    assert_eq!((allocs, frees), (0, 0));
}

#[test]
fn slot_rings_allocate_nothing_once_made() {
    let (mut producer, mut consumer) = SlotRing::new((0..4).map(|_| vec![0.0f32; BLOCK * 2]))
        .on_free(|| {})
        .on_ready(|| {})
        .split();
    let (allocs, frees) = counted(|| {
        for round in 0..1000 {
            // Fill what is free, hand it over, use it, recycle it: stale or not, nothing
            // is ever dropped.
            while let Some(mut slot) = producer.take_or_notify() {
                slot[0] = round as f32;
                producer.send(slot).unwrap();
            }
            while let Some(slot) = consumer.recv_or_notify() {
                assert_eq!(slot[0], round as f32);
                consumer.recycle(slot).unwrap();
            }
        }
    });
    assert_eq!((allocs, frees), (0, 0));
    assert_eq!(producer.free(), 4);
}

#[test]
#[ignore = "timing: run in release with --ignored --nocapture"]
fn kernel_speed() {
    // 20 ms blocks of stereo 48 kHz from 2, 4 and 8 parts, each block a separate call as
    // in playback, finished (limited) once. "steady" parts have constant gains; "ramping"
    // parts are inside fades for every frame, the worst case.
    const BLOCKS: usize = 500; // 10 s of audio per run
    const RUNS: usize = 7;
    let mut out = vec![0.0f32; BLOCK * 2];
    println!("parts  level     ns/frame  ns/sample  ns/(part*frame)");
    for parts in [2usize, 4, 8] {
        let sources: Vec<Vec<f32>> = (0..parts).map(|s| source(s, BLOCKS * BLOCK)).collect();
        for ramping in [false, true] {
            let envs = envelopes(parts, BLOCKS * BLOCK, ramping);
            mix_blocks(&mut out, &sources, &envs, BLOCKS); // warm up
            let best = (0..RUNS)
                .map(|_| {
                    let started = Instant::now();
                    mix_blocks(&mut out, &sources, &envs, BLOCKS);
                    started.elapsed()
                })
                .min()
                .unwrap_or(Duration::ZERO);
            let frames = (BLOCKS * BLOCK) as f64;
            let ns_frame = best.as_nanos() as f64 / frames;
            println!(
                "{parts:>5}  {:<8} {ns_frame:>9.2}  {:>9.2}  {:>15.2}",
                if ramping { "ramping" } else { "steady" },
                ns_frame / 2.0,
                ns_frame / parts as f64,
            );
        }
    }
}
