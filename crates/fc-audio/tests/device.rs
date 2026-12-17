//! Plays half a second of a quiet sine on the real default output device and checks the
//! clock against wall time. Skips when there is no output device.
//!
//! Audible, so opt-in: set `FRAMECUT_DEVICE_TESTS=1`. Nobody wants a beep from `cargo test`
//! while using the machine.

use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use fc_audio::{AudioError, AudioOutput, OutputOptions, PlaybackClock};
use fc_core::Time;

fn open() -> Option<AudioOutput> {
    if std::env::var_os("FRAMECUT_DEVICE_TESTS").is_none() {
        eprintln!("skipping: audible test; set FRAMECUT_DEVICE_TESTS=1 to run it");
        return None;
    }
    let options = OutputOptions {
        max_buffered: Duration::from_secs(1),
        ..OutputOptions::default()
    };
    match AudioOutput::open_default(options) {
        Ok(out) => Some(out),
        Err(AudioError::NoDevice) => {
            eprintln!("skipping: no audio output device");
            None
        }
        Err(e) => {
            eprintln!("skipping: the default output device did not open: {e}");
            None
        }
    }
}

fn micros(t: Time) -> f64 {
    t.as_secs_f64() * 1e6
}

#[test]
fn default_device_plays_a_sine_and_the_clock_follows() {
    let Some(mut out) = open() else {
        return;
    };
    let format = out.format();
    let clock = out.clock();
    eprintln!(
        "device: {} at {} Hz, {} channels, {}",
        out.device_name(),
        format.sample_rate,
        format.channels,
        out.device_sample_format()
    );

    // Half a second of 440 Hz at -30 dBFS, starting at an arbitrary timeline time.
    let rate = format.sample_rate as usize;
    let channels = usize::from(format.channels);
    let frames = rate / 2;
    let samples: Vec<f32> = (0..frames)
        .flat_map(|i| {
            let s = 0.03 * (TAU * 440.0 * i as f32 / rate as f32).sin();
            std::iter::repeat_n(s, channels)
        })
        .collect();
    let start = Time::from_secs_int(10);
    out.flush_to(start);
    assert_eq!(out.push(start, &samples).unwrap(), frames);
    out.finish();
    assert_eq!(clock.now(), start);
    assert!(!clock.is_running());
    assert_eq!(out.periods(), 0, "a paused stream must not call back");

    out.play().unwrap();
    assert!(clock.is_running());
    let played = Instant::now();
    while clock.now() == start {
        assert!(
            played.elapsed() < Duration::from_secs(1),
            "the clock never started"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let startup = played.elapsed();

    // Sample the clock against wall time for 300 ms.
    let wall0 = Instant::now();
    let clock0 = clock.now();
    let mut offsets = Vec::new();
    let mut last = clock0;
    while wall0.elapsed() < Duration::from_millis(300) {
        std::thread::sleep(Duration::from_millis(2));
        let now = clock.now();
        let wall = wall0.elapsed();
        assert!(now >= last, "clock stepped back: {last:?} -> {now:?}");
        last = now;
        offsets.push(micros(now - clock0) - wall.as_secs_f64() * 1e6);
    }
    let advanced = last - clock0;
    let wall = wall0.elapsed();

    // Cost of one clock read.
    let reads = 100_000;
    let t = Instant::now();
    for _ in 0..reads {
        std::hint::black_box(clock.now());
    }
    let read_ns = t.elapsed().as_nanos() as f64 / f64::from(reads);

    out.pause().unwrap();
    let held = clock.now();
    assert!(!clock.is_running());
    std::thread::sleep(Duration::from_millis(50));
    let periods = out.periods();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(clock.now(), held, "a paused clock must not move");
    assert_eq!(
        out.periods(),
        periods,
        "a paused stream must stop calling back"
    );

    offsets.sort_by(f64::total_cmp);
    let median = offsets[offsets.len() / 2];
    let jitter = offsets
        .iter()
        .map(|o| (o - median).abs())
        .fold(0.0, f64::max);
    let drift_us = micros(advanced) - wall.as_secs_f64() * 1e6;
    eprintln!(
        "startup {:.1} ms, latency {:?}, {} samples over {:.0} ms: drift {drift_us:+.0} us, \
         jitter max {jitter:.0} us (p50 {median:+.0} us), clock read {read_ns:.0} ns, \
         underruns {:?}",
        startup.as_secs_f64() * 1e3,
        out.output_latency(),
        offsets.len(),
        wall.as_secs_f64() * 1e3,
        out.underruns(),
    );
    assert!(drift_us.abs() < 5_000.0, "clock drifted {drift_us} us");
    assert!(jitter < 2_000.0, "clock jitter {jitter} us");
    assert_eq!(out.underruns().events, 0);
}
