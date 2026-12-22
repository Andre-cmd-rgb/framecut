use fc_core::TimeBase;

use super::*;
use crate::alloc_count::counted;

fn r(num: i64, den: i64) -> Rational {
    Rational::new(num, den)
}

fn secs(num: i64, den: i64) -> Time {
    Time::from_seconds(r(num, den))
}

fn frame(n: i64, rate: i64) -> Time {
    Time::from_ticks(n, TimeBase::new(1, rate))
}

/// A mono sine of `hz` sampled at `rate`: `n` samples from sample `first`.
fn sine(hz: f64, rate: f64, first: i64, n: usize) -> Vec<f32> {
    (0..n as i64)
        .map(|i| (2.0 * PI * hz * (first + i) as f64 / rate).sin() as f32 * 0.5)
        .collect()
}

/// `frames` output frames of `source` (mono, from sample 0) along `map` at `rate`, in one go.
fn read(source: &[f32], map: &SourceMap, start: Time, rate: u32, frames: usize) -> Vec<f32> {
    let stride = map.stride(start, rate);
    let sinc = Sinc::new(stride.ratio());
    let mut row = vec![0.0; sinc.taps()];
    let mut out = vec![0.0; frames];
    sinc.read(source, 0, 1, &stride, 0, &mut row, &mut out);
    out
}

#[test]
fn a_sine_keeps_its_phase_and_gets_the_pitch_of_the_speed() {
    // Source rate, output rate, speed: slow motion, double speed, the 24000/1001 conform both
    // ways, and rate conversions alone and together with a speed.
    let cases = [
        (48_000, 48_000, r(2, 5)),
        (48_000, 48_000, r(2, 1)),
        (48_000, 48_000, r(1000, 1001)),
        (48_000, 48_000, r(1001, 1000)),
        (44_100, 48_000, Rational::ONE),
        (96_000, 48_000, Rational::ONE),
        (48_000, 44_100, Rational::ONE),
        (44_100, 48_000, r(2, 5)),
        (8_000, 48_000, r(3, 2)),
    ];
    for (from, to, speed) in cases {
        // The clip starts 1.25 s into the timeline and reads its source from 800/48000 s.
        let (timeline, source_in) = (secs(5, 4), secs(800, 48_000));
        let hz = 997.0;
        let source = sine(hz, f64::from(from), 0, from as usize * 2);
        let map = SourceMap::new(timeline, source_in, speed, from);
        let out = read(&source, &map, timeline, to, 9600);
        let speed = speed.to_f64();
        let mut worst = 0.0f64;
        // Past the filter's reach before the source's first sample.
        let skip = 200;
        for (n, s) in out.iter().enumerate().skip(skip) {
            let t = source_in.as_secs_f64() + n as f64 / f64::from(to) * speed;
            let ideal = (2.0 * PI * hz * t).sin() * 0.5;
            worst = worst.max((f64::from(*s) - ideal).abs());
        }
        assert!(worst < 1e-4, "{from} -> {to} at {speed}: off by {worst:e}");
    }
}

#[test]
fn a_constant_level_stays_exactly_that_level() {
    for ratio in [r(2, 5), r(147, 160), r(1001, 1000), r(2, 1), r(17, 3)] {
        let map = SourceMap::new(Time::ZERO, Time::ZERO, ratio, 48_000);
        let out = read(&vec![0.5; 20_000], &map, frame(200, 48_000), 48_000, 2000);
        assert!(
            out.iter().all(|s| (s - 0.5).abs() < 3e-7),
            "{ratio}: {:?}",
            out.iter()
                .fold(0.5f32, |a, s| if (s - 0.5).abs() > (a - 0.5).abs() {
                    *s
                } else {
                    a
                })
        );
    }
}

#[test]
fn what_would_alias_is_removed_and_the_audible_band_is_flat() {
    let level = |hz: f64, speed: Rational| {
        let source = sine(hz, 48_000.0, 0, 48_000);
        let map = SourceMap::new(Time::ZERO, Time::ZERO, speed, 48_000);
        let out = read(&source, &map, frame(400, 48_000), 48_000, 8000);
        let rms = (out.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / 8000.0).sqrt();
        20.0 * (rms / (0.5 / 2f64.sqrt())).log10()
    };
    let double = r(2, 1);
    // At double speed 10 kHz becomes 20 kHz and stays; 14 kHz would become 28 kHz, which
    // 48 kHz can't hold: silence, not a false 20 kHz.
    assert!(level(10_000.0, double).abs() < 0.1);
    assert!(
        level(14_000.0, double) < -75.0,
        "{}",
        level(14_000.0, double)
    );
    // The conform keeps the whole audible band.
    let conform = r(1000, 1001);
    for hz in [50.0, 1000.0, 10_000.0, 20_000.0] {
        assert!(level(hz, conform).abs() < 0.1, "{hz}");
    }
    // Slow motion makes no images: only the pitched-down tone is left. Compare with it.
    let source = sine(18_000.0, 48_000.0, 0, 48_000);
    let map = SourceMap::new(Time::ZERO, Time::ZERO, r(1, 2), 48_000);
    let out = read(&source, &map, frame(400, 48_000), 48_000, 8000);
    let worst = out
        .iter()
        .enumerate()
        .map(|(n, s)| {
            let t = (400 + n) as f64 / 48_000.0 / 2.0;
            (f64::from(*s) - (2.0 * PI * 18_000.0 * t).sin() * 0.5).abs()
        })
        .fold(0.0, f64::max);
    assert!(worst < 5e-4, "{worst:e}");
}

#[test]
fn blocks_of_any_size_give_the_same_samples_bit_for_bit() {
    // Two hours in, at speeds and rates with awkward fractions, from off-grid starts.
    for (speed, from, to) in [
        (r(2, 5), 48_000, 48_000),
        (r(1000, 1001), 44_100, 48_000),
        (r(2, 1), 48_000, 44_100),
        (r(1_234_567, 1_000_003), 96_000, 48_000),
    ] {
        let start = secs(7200 * 30_000 + 1001, 30_000);
        let map = SourceMap::new(secs(1001, 30_000), secs(1, 7), speed, from);
        let sinc = Sinc::new(map.ratio(to));
        let whole = map.stride(start, to);
        let needs = sinc.needs(&whole, 0..3000);
        let source: Vec<f32> = (0..(needs.end - needs.start) * 2)
            .map(|i| ((i * 7919 % 1999) as f32 / 1999.0 - 0.5) * 0.8)
            .collect();
        let mut row = vec![0.0; sinc.taps()];
        let mut one = vec![0.0; 3000 * 2];
        sinc.read(&source, needs.start, 2, &whole, 0, &mut row, &mut one);
        let mut at = 0i64;
        for size in [1i64, 7, 960, 333, 1024, 675] {
            // A block starting there, and the same block read from its own window.
            let block_start = start + frame(at, i64::from(to));
            let stride = map.stride(block_start, to);
            let own = sinc.needs(&stride, 0..size);
            let window = &source
                [((own.start - needs.start) * 2) as usize..((own.end - needs.start) * 2) as usize];
            let mut block = vec![0.0; size as usize * 2];
            sinc.read(window, own.start, 2, &stride, 0, &mut row, &mut block);
            assert_eq!(
                block,
                one[at as usize * 2..(at + size) as usize * 2],
                "{speed} at {at}"
            );
            // The same from the middle of the long stride.
            sinc.read(&source, needs.start, 2, &whole, at, &mut row, &mut block);
            assert_eq!(block, one[at as usize * 2..(at + size) as usize * 2]);
            at += size;
        }
        assert_eq!(at, 3000);
    }
}

#[test]
fn channels_are_filtered_apart_and_alike() {
    let left = sine(440.0, 48_000.0, 0, 4000);
    let map = SourceMap::new(Time::ZERO, Time::ZERO, r(3, 4), 48_000);
    let stride = map.stride(frame(100, 48_000), 48_000);
    let sinc = Sinc::new(stride.ratio());
    let mut row = vec![0.0; sinc.taps()];
    let mut mono = vec![0.0; 1000];
    sinc.read(&left, 0, 1, &stride, 0, &mut row, &mut mono);
    for channels in [2usize, 3, 6] {
        let source: Vec<f32> = left
            .iter()
            .flat_map(|s| (0..channels).map(move |c| s * (c as f32 + 1.0) * 0.25))
            .collect();
        let mut out = vec![0.0; 1000 * channels];
        sinc.read(&source, 0, channels, &stride, 0, &mut row, &mut out);
        for (n, f) in out.chunks(channels).enumerate() {
            for (c, s) in f.iter().enumerate() {
                let want = mono[n] * (c as f32 + 1.0) * 0.25;
                assert!((s - want).abs() < 1e-5, "{channels} channels, frame {n}");
            }
        }
    }
}

#[test]
fn outside_the_source_is_silence_and_an_impulse_is_symmetric() {
    let map = SourceMap::new(Time::ZERO, Time::ZERO, r(1, 2), 48_000);
    let stride = map.stride(Time::ZERO, 48_000);
    let sinc = Sinc::new(0.5);
    assert_eq!(sinc.taps(), 64);
    // Output frame 0 at source sample 0 needs 31 samples before it and 32 after.
    assert_eq!(sinc.needs(&stride, 0..1), -31..33);
    assert_eq!(sinc.needs(&stride, 0..3), -31..34);
    let mut row = vec![0.0; 64];
    let mut out = vec![9.0; 400];
    // One sample at source position 100, nothing else: output frame 200 is that sample.
    sinc.read(&[1.0], 100, 1, &stride, 0, &mut row, &mut out);
    assert!((out[200] - 1.0).abs() < 1e-6, "{}", out[200]);
    for d in 1..64 {
        assert!((out[200 - d] - out[200 + d]).abs() < 1e-6, "at {d}");
    }
    assert!(out[..136].iter().all(|&s| s == 0.0));
    assert!(out[265..].iter().all(|&s| s == 0.0));
}

#[test]
fn unit_speed_reads_whole_samples() {
    // A clip on a 29.97 fps timeline starts between two samples (1601.6): its samples pass
    // untouched, each the nearest, one after another in every block.
    let start = secs(1001, 30_000);
    let map = SourceMap::new(start, Time::ZERO, Rational::ONE, 48_000);
    assert!(map.is_unit(48_000) && !map.is_unit(44_100));
    assert!(!SourceMap::new(start, Time::ZERO, r(2, 1), 48_000).is_unit(48_000));
    // Double speed of a 24 kHz source is one source sample per output sample too.
    assert!(SourceMap::new(start, Time::ZERO, r(2, 1), 24_000).is_unit(48_000));
    let stride = map.stride(Time::ZERO, 48_000);
    for n in 1600..1700 {
        assert_eq!(stride.nearest(n), n - 1602);
        let later = map.stride(frame(n, 48_000), 48_000);
        assert_eq!(later.nearest(5), n + 5 - 1602);
    }
    // Exactly halfway always goes the same way.
    let half = SourceMap::new(Time::ZERO, frame(1, 96_000), Rational::ONE, 48_000);
    let stride = half.stride(secs(-1, 1), 48_000);
    for n in 47_990..48_010 {
        assert_eq!(stride.nearest(n), n - 48_000 + 1);
    }
}

#[test]
fn pieces_of_a_split_clip_have_equal_maps() {
    let speed = r(1000, 1001);
    let whole = SourceMap::new(secs(1001, 30_000), secs(3, 7), speed, 44_100);
    let cut = secs(1001 * 500, 30_000);
    let source_at_cut = secs(3, 7) + (cut - secs(1001, 30_000)).scale(speed);
    assert_eq!(whole, SourceMap::new(cut, source_at_cut, speed, 44_100));
    // A slip or another speed is another map.
    assert_ne!(
        whole,
        SourceMap::new(cut, source_at_cut + frame(1, 44_100), speed, 44_100)
    );
    assert_ne!(
        whole,
        SourceMap::new(cut, source_at_cut, Rational::ONE, 44_100)
    );
    assert_eq!(whole.span(secs(1, 1)), 44_056); // 44100 * 1000/1001 = 44055.9…
}

#[test]
fn absurd_times_and_ratios_stay_finite() {
    let far = Time::from_seconds(r(i64::MAX - 1, 3));
    let odd = secs(1, i64::MAX);
    for (timeline, source, speed) in [
        (far, odd, r(i64::from(i32::MAX), 7)),
        (odd, far, r(7, i64::from(i32::MAX))),
        (
            secs(1, i64::MAX - 2),
            odd,
            r(i64::from(i32::MAX), i64::from(i32::MAX) - 1),
        ),
    ] {
        let map = SourceMap::new(timeline, source, speed, 768_000);
        let stride = map.stride(secs(5, i64::MAX - 4), 44_100);
        let _ = (
            stride.floor(1 << 20),
            stride.nearest(-(1 << 20)),
            map.span(far),
        );
        let sinc = Sinc::new(stride.ratio());
        let mut row = vec![0.0; sinc.taps()];
        let mut out = [9.0; 4];
        sinc.read(&[0.5; 10], 0, 1, &stride, 0, &mut row, &mut out);
        assert!(out.iter().all(|s| s.is_finite()));
    }
    assert_eq!(Sinc::new(f64::NAN).taps(), 64);
    assert_eq!(Sinc::new(1e9).taps(), 64 * 64);
}

#[test]
fn reading_allocates_nothing() {
    let map = SourceMap::new(Time::ZERO, Time::ZERO, r(147, 160), 48_000);
    let sinc = Sinc::new(map.ratio(48_000));
    let source = vec![0.1f32; 4096];
    let mut row = vec![0.0; sinc.taps()];
    let mut out = vec![0.0; 960 * 2];
    let (allocs, frees) = counted(|| {
        for block in 0..3 {
            let stride = map.stride(frame(block * 960, 48_000), 48_000);
            sinc.read(&source, -100, 2, &stride, 0, &mut row, &mut out);
        }
    });
    assert_eq!((allocs, frees), (0, 0));
}
