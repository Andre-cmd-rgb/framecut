use fc_core::Rational;

use super::*;
use crate::clock::Line;

const MS: u64 = 1_000_000;
const RATE: u32 = 48_000;
const FORMAT: AudioFormat = AudioFormat {
    sample_rate: RATE,
    channels: 2,
};
/// 10 ms periods.
const PERIOD: usize = 480;

fn ms(n: i64) -> Time {
    Time::from_seconds(Rational::new(n, 1000))
}

fn us(n: i64) -> Time {
    Time::from_seconds(Rational::new(n, 1_000_000))
}

fn frames(n: i64) -> Time {
    Time::from_ticks(n, TimeBase::new(1, i64::from(RATE)))
}

/// A feeder plus a fake device driven on a manual clock.
struct Rig {
    clock: Arc<ClockCore>,
    feeder: Feeder,
    callback: Callback,
    last: Time,
}

impl Rig {
    fn new(capacity_frames: usize) -> Rig {
        let clock = Arc::new(ClockCore::manual(Time::ZERO, 1));
        let (feeder, callback) = Feeder::new(FORMAT, capacity_frames, clock.clone(), Time::ZERO);
        Rig {
            clock,
            feeder,
            callback,
            last: Time::ZERO,
        }
    }

    fn at(&self, ns: u64) {
        self.clock.set_manual_ns(ns);
    }

    /// One device period of `n` frames at `ns`, heard `latency_ns` later.
    fn period(&mut self, ns: u64, n: usize, latency_ns: u64) -> Vec<f32> {
        self.at(ns);
        let mut out = vec![f32::NAN; n * 2];
        self.callback.render(&mut out, latency_ns);
        out
    }

    /// The clock at `ns`, checked never to step back from the previous reading.
    fn now(&mut self, ns: u64) -> Time {
        self.at(ns);
        let t = self.clock.now();
        assert!(
            t >= self.last,
            "clock stepped back: {:?} -> {t:?}",
            self.last
        );
        self.last = t;
        t
    }

    /// Pushes `n` frames of `value` at `start`.
    fn push(&mut self, start: Time, n: usize, value: f32) -> usize {
        self.feeder.push(start, &vec![value; n * 2]).unwrap()
    }
}

/// Interleaved stereo samples for frames `first..first + n`, each holding its frame number.
fn numbered(first: usize, n: usize) -> Vec<f32> {
    (first..first + n)
        .flat_map(|f| [f as f32, f as f32])
        .collect()
}

/// A cheap deterministic generator: no extra test dependencies.
fn xorshift(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

#[test]
fn clock_follows_heard_samples() {
    let mut rig = Rig::new(RATE as usize);
    assert_eq!(rig.push(Time::ZERO, 24_000, 0.25), 24_000);
    assert_eq!(rig.feeder.next_time(), ms(500));
    rig.feeder.set_playing(true);
    let latency = 25 * MS;
    for p in 0..40u64 {
        let t = p * 10 * MS;
        let out = rig.period(t, PERIOD, latency);
        assert!(out.iter().all(|&s| s == 0.25));
        for offset in [0, 3 * MS, 7 * MS, 9_999_999] {
            let now = t + offset;
            let expected = ms(now as i64 / MS as i64 - 25).max(Time::ZERO);
            let got = rig.now(now);
            // Exact to the tick at whole milliseconds; within a tick otherwise.
            assert!(
                (got - expected).abs_le(us(1)) || !now.is_multiple_of(MS),
                "at {now} ns: {got:?}, expected {expected:?}"
            );
        }
    }
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
    assert_eq!(rig.feeder.buffered_frames(), 24_000 - 40 * PERIOD);
}

#[test]
fn underrun_holds_the_clock_until_audio_returns() {
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 1200, 0.5); // 25 ms
    rig.feeder.set_playing(true);
    let latency = 20 * MS;
    rig.period(0, PERIOD, latency);
    rig.period(10 * MS, PERIOD, latency);
    let out = rig.period(20 * MS, PERIOD, latency);
    assert!(out[..480].iter().all(|&s| s == 0.5));
    assert!(out[480..].iter().all(|&s| s == 0.0));
    assert_eq!(rig.feeder.shared.underruns(), (1, 240));
    rig.period(30 * MS, PERIOD, latency);
    assert_eq!(rig.feeder.shared.underruns(), (2, 720));
    // The last real frame is heard at 20 + 20 + 5 ms; the clock holds there.
    assert_eq!(rig.now(44 * MS), ms(24));
    assert_eq!(rig.now(45 * MS), ms(25));
    assert_eq!(rig.now(200 * MS), ms(25));
    assert!(rig.feeder.shared.clock.is_running());

    // Audio returns at 50 ms and is heard 20 ms later; the clock moves on from 25 ms.
    assert_eq!(rig.push(ms(25), PERIOD, 0.5), PERIOD);
    rig.period(50 * MS, PERIOD, latency);
    assert_eq!(rig.now(60 * MS), ms(25));
    assert_eq!(rig.now(70 * MS), ms(25));
    assert_eq!(rig.now(75 * MS), ms(30));
}

#[test]
fn pause_freezes_and_play_resumes_without_a_jump() {
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..=10u64 {
        rig.period(p * 10 * MS, PERIOD, 30 * MS);
    }
    rig.at(105 * MS);
    rig.feeder.set_playing(false);
    let held = rig.now(105 * MS);
    assert_eq!(held, ms(75));
    assert!(!rig.feeder.shared.clock.is_running());
    // A late period after pause outputs silence and consumes nothing.
    let buffered = rig.feeder.buffered_frames();
    let out = rig.period(110 * MS, PERIOD, 30 * MS);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.feeder.buffered_frames(), buffered);
    assert_eq!(rig.now(500 * MS), held);
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));

    // The device kept the 35 ms it had queued (75..110 ms) across the pause, so the first
    // period after play is heard 35 ms later, in line with the held position.
    rig.at(600 * MS);
    rig.feeder.set_playing(true);
    assert_eq!(rig.now(600 * MS), held);
    rig.period(600 * MS, PERIOD, 35 * MS);
    // One period to confirm the device's timing; the clock keeps holding meanwhile.
    assert_eq!(rig.now(605 * MS), held);
    rig.period(610 * MS, PERIOD, 35 * MS);
    assert_eq!(rig.now(611 * MS), ms(86));
    assert_eq!(rig.now(620 * MS), ms(95));
    assert_eq!(rig.feeder.shared.contended(), 0);
}

#[test]
fn pause_and_play_between_two_periods_still_restart_the_device() {
    // Both calls land before the callback runs again: it never sees the stream paused, but
    // the device was restarted, so its timing must settle again before the clock moves.
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..5u64 {
        rig.period(p * 10 * MS, PERIOD, 30 * MS);
    }
    rig.at(45 * MS);
    rig.feeder.set_playing(false);
    let held = rig.now(45 * MS);
    rig.at(300 * MS);
    rig.feeder.set_playing(true);
    rig.period(300 * MS, PERIOD, 30 * MS);
    assert_eq!(
        rig.now(309 * MS),
        held,
        "settling again, not trusting the first period"
    );
    rig.period(310 * MS, PERIOD, 30 * MS);
    assert!(rig.now(345 * MS) > held);
}

#[test]
fn waits_for_the_device_to_really_start() {
    // Timestamps recorded from WASAPI on the development laptop: the device position stays
    // at zero for two periods, so the first reports claim the first frame is heard
    // immediately, then 10 ms in; from the third period on, 20.09 ms in.
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.at(0);
    rig.feeder.set_playing(true);
    let truth = |ns: u64| {
        Time::from_seconds(Rational::new(
            (ns as i64 - 20_090_000).max(0),
            1_000_000_000,
        ))
    };
    let periods = [
        (1_009_000, 1056, 0),
        (10_258_000, 480, 22_000_000),
        (19_972_000, 480, 32_000_000),
        (29_902_000, 480, 32_188_000),
        (40_113_000, 480, 31_979_000),
        (50_007_000, 480, 32_083_000),
    ];
    let mut first_move = None;
    for (callback_ns, frames, latency_ns) in periods {
        rig.period(callback_ns, frames, latency_ns);
        for now in (callback_ns..callback_ns + 9 * MS).step_by(500_000) {
            let got = rig.now(now);
            // Never ahead of what is really heard (beyond the reports' own jitter).
            assert!(
                got <= truth(now) + us(150),
                "at {now}: {got:?} > {:?}",
                truth(now)
            );
            if got > Time::ZERO && first_move.is_none() {
                first_move = Some(now);
            }
        }
    }
    // It starts at the fourth period, about one period after the audio did.
    assert_eq!(first_move, Some(29_902_000));
    assert!((rig.now(60 * MS) - truth(60 * MS)).abs_le(us(150)));
}

#[test]
fn flush_while_playing_restarts_at_the_new_time() {
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..5u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    rig.at(55 * MS);
    let target = Time::from_secs_int(10);
    rig.feeder.flush_to(target);
    rig.last = Time::ZERO; // a seek may go anywhere
    assert_eq!(rig.feeder.buffered_frames(), 0);
    assert_eq!(rig.now(55 * MS), target);
    assert_eq!(rig.feeder.next_time(), target);

    assert_eq!(rig.push(target, 4800, 0.5), 4800);
    let out = rig.period(60 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.5));
    // Old audio still in the device plays until 80 ms; the clock holds at the target.
    assert_eq!(rig.now(70 * MS), target);
    assert_eq!(rig.now(80 * MS), target);
    assert_eq!(rig.now(85 * MS), target + ms(5));
}

#[test]
fn seeks_while_paused_free_the_whole_ring_and_hold_the_clock() {
    // A 100 ms ring, two thirds full when playback pauses.
    let mut rig = Rig::new(4800);
    assert_eq!(rig.push(Time::ZERO, 4800, 0.1), 4800);
    rig.feeder.set_playing(true);
    for p in 0..3u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    rig.at(35 * MS);
    rig.feeder.set_playing(false);
    assert_eq!(rig.now(35 * MS), ms(15));
    assert_eq!(rig.feeder.buffered_frames(), 4800 - 3 * PERIOD);

    // Seeks while paused, each followed by a full ring of new audio. The device doesn't run,
    // yet each seek frees the whole ring at once and the clock shows the new time at once.
    for (k, secs) in [(1u64, 7i64), (2, 3), (3, 3)] {
        rig.at(40 * MS + k);
        let to = Time::from_secs_int(secs);
        rig.feeder.flush_to(to);
        rig.last = Time::ZERO;
        assert_eq!(rig.now(40 * MS + k), to);
        assert_eq!(rig.feeder.buffered_frames(), 0);
        assert_eq!(rig.feeder.space_frames(), 4800);
        assert_eq!(rig.push(to, 4800, k as f32), 4800);
        assert!(!rig.clock.is_running());
    }
    // A late period from the paused device: silent, consumes nothing, leaves the clock.
    let out = rig.period(50 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.feeder.buffered_frames(), 4800);
    assert_eq!(rig.now(60 * MS), Time::from_secs_int(3));

    // Play: the last seek's audio from its first frame, and the clock from its time.
    rig.at(100 * MS);
    rig.feeder.set_playing(true);
    let out = rig.period(100 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 3.0), "{:?}", &out[..4]);
    rig.period(110 * MS, PERIOD, 20 * MS);
    assert_eq!(rig.now(120 * MS), Time::from_secs_int(3));
    assert_eq!(rig.now(125 * MS), Time::from_secs_int(3) + ms(5));
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
    assert_eq!(rig.feeder.shared.contended(), 0);
}

#[test]
fn replacing_queued_audio_keeps_the_clock_running() {
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    // Six 10 ms periods heard 20 ms later: the device has read up to 60 ms.
    for p in 0..6u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    assert_eq!(rig.now(55 * MS), ms(35));
    // New audio from 30 ms (where the speaker was a moment ago), each sample holding its
    // timeline frame number, so the test can see exactly where playback continues.
    let first = 30 * RATE as usize / 1000;
    let samples = numbered(first, 9600);
    assert_eq!(rig.feeder.replace_queued(ms(30), &samples).unwrap(), 9600);
    assert_eq!(rig.feeder.next_time(), ms(230));
    // Until the callback runs, the new audio waits behind the old (500 - 60 ms of it).
    assert_eq!(rig.feeder.buffered_frames(), 24_000 - 2880 + 9600);
    // The clock never held: it runs straight on through the swap.
    assert_eq!(rig.now(56 * MS), ms(36));
    let out = rig.period(60 * MS, PERIOD, 20 * MS);
    assert_eq!(
        out[0], 2880.0,
        "continues at the frame after the device's last"
    );
    assert!(
        out.chunks(2)
            .enumerate()
            .all(|(i, s)| s[0] == (2880 + i) as f32)
    );
    // The old audio and the new audio's first 30 ms (already played) are gone.
    assert_eq!(rig.feeder.buffered_frames(), 9600 - 1440 - PERIOD);
    assert_eq!(rig.now(65 * MS), ms(45));
    assert_eq!(rig.now(75 * MS), ms(55));
    rig.period(70 * MS, PERIOD, 20 * MS);
    assert_eq!(rig.now(85 * MS), ms(65));
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
    assert_eq!(rig.feeder.shared.contended(), 0);
    assert!(rig.feeder.replace_queued(ms(0), &[0.0; 3]).is_err());
}

#[test]
fn shifting_renames_times_and_disturbs_nothing() {
    // Silence from 1 s while another clock runs; once this one moves, it is set to the other
    // and the queue gets real sound for the new times.
    let mut rig = Rig::new(RATE as usize);
    rig.feeder.flush_to(ms(1000));
    rig.last = ms(1000);
    rig.push(ms(1000), 12_000, 0.0);
    rig.feeder.set_playing(true);
    let latency = 20 * MS;
    for p in 0..4u64 {
        rig.period(p * 10 * MS, PERIOD, latency);
    }
    assert_eq!(rig.now(35 * MS), ms(1015));
    rig.feeder.shift(ms(500));
    assert_eq!(rig.now(35 * MS), ms(1515), "the same instant, renamed");
    assert_eq!(rig.now(38 * MS), ms(1518), "still running");
    assert_eq!(rig.feeder.next_time(), ms(1750));
    assert_eq!(rig.feeder.buffered_frames(), 12_000 - 4 * PERIOD);
    // The callback goes on updating the clock in the same generation.
    let out = rig.period(40 * MS, PERIOD, latency);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.now(59 * MS), ms(1539));
    assert_eq!(rig.now(65 * MS), ms(1545));
    // Replaced from the time heard, and pushed on at the new times.
    let from = ms(1530);
    let n = rig
        .feeder
        .replace_queued(from, &vec![0.5; 220 * 48 * 2])
        .unwrap();
    assert_eq!(n, 220 * 48);
    assert_eq!(rig.push(ms(1750), PERIOD, 0.25), PERIOD);
    let out = rig.period(66 * MS, PERIOD, 4 * MS);
    assert!(out.iter().all(|&s| s == 0.5));
    assert_eq!(rig.now(71 * MS), ms(1551));
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
}

#[test]
fn a_replacement_that_does_not_fit_continues_with_push() {
    // A 300 ms ring, nearly full of old audio when the new arrives.
    let mut rig = Rig::new(14_400);
    rig.push(Time::ZERO, 14_400, 0.1);
    rig.feeder.set_playing(true);
    rig.period(0, PERIOD, 20 * MS);
    rig.period(10 * MS, PERIOD, 20 * MS);
    // 960 frames free: the first 960 of 4800 new frames go in.
    let new = numbered(0, 4800);
    assert_eq!(rig.feeder.replace_queued(Time::ZERO, &new).unwrap(), 960);
    assert_eq!(rig.feeder.next_time(), frames(960));
    // The callback drops the old audio and the 960 new frames it had already played: none
    // left, so the period pads, and the rest follows with an ordinary push.
    let out = rig.period(20 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.feeder.push(frames(960), &new[960 * 2..]).unwrap(), 3840);
    let out = rig.period(30 * MS, PERIOD, 20 * MS);
    assert_eq!(out[0], 960.0, "no frame repeated or lost");
    // A flush forgets a replacement the callback hasn't applied.
    rig.feeder.replace_queued(frames(1000), &new[..20]).unwrap();
    rig.feeder.flush_to(Time::from_secs_int(5));
    rig.last = Time::ZERO;
    assert_eq!(rig.push(Time::from_secs_int(5), 480, 0.5), 480);
    let out = rig.period(40 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.5));
}

#[test]
fn a_replacement_shorter_than_what_the_device_played_stays_in_step() {
    // A 100 ms ring. The device has read 1440 frames; the ring is topped up again, so only
    // 440 frames of the new audio fit, fewer than the 1440 the device already played.
    let mut rig = Rig::new(4800);
    rig.push(Time::ZERO, 4800, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..3u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    rig.push(frames(4800), 1000, 0.1);
    let new = numbered(0, 4800);
    assert_eq!(rig.feeder.replace_queued(Time::ZERO, &new).unwrap(), 440);
    // Old audio and all 440 new frames dropped; 1000 more are owed, so the period pads.
    let out = rig.period(30 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.feeder.push(frames(440), &new[440 * 2..]).unwrap(), 4360);
    // The owed frames go as they arrive: playback continues right after the device's last.
    let out = rig.period(40 * MS, PERIOD, 20 * MS);
    assert_eq!(out[0], 1440.0, "in step with the frames played");
    assert!(
        out.chunks(2)
            .enumerate()
            .all(|(i, s)| s == [(1440 + i) as f32; 2])
    );
    assert_eq!(rig.feeder.buffered_frames(), 4360 - 1000 - PERIOD);
    assert_eq!(rig.feeder.shared.underruns(), (1, PERIOD as u64));
    rig.now(45 * MS);
    rig.now(75 * MS);
}

#[test]
fn the_callback_never_plays_a_replacement_before_its_marker() {
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 960, 0.25);
    rig.feeder.set_playing(true);
    rig.period(0, PERIOD, 20 * MS);
    // The new audio is in the ring, its marker not published yet.
    let (marker, taken) = rig
        .feeder
        .stage_replacement(frames(240), &numbered(240, 2000))
        .unwrap()
        .unwrap();
    assert_eq!(taken, 2000);
    let out = rig.period(10 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.25), "the old audio plays out");
    // Out of old audio: silence, not the new audio from frame 240 (a repeat).
    let out = rig.period(20 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.0), "{:?}", &out[..4]);
    rig.feeder.publish_replacement(marker);
    let out = rig.period(30 * MS, PERIOD, 20 * MS);
    assert_eq!(out[0], 960.0, "the frame after the device's last");
}

#[test]
fn replacements_racing_the_callback_keep_every_frame_in_order() {
    // Real threads: a fake device renders periods of random length as fast as it can while
    // this thread replaces the queued audio again and again from just behind the device's
    // position and tops the ring up. Every sample holds its frame number (plus one; zero is
    // padding), so the device checks that each frame it plays is exactly the one after the
    // last, across every seam, whatever the interleaving.
    const RING: usize = 4096;
    const WRAP: u64 = 1 << 22; // frame numbers stay exact in f32
    let value = |f: u64| ((f % WRAP) + 1) as f32;
    let clock = Arc::new(ClockCore::new(Time::ZERO, 1));
    let (mut feeder, mut callback) = Feeder::new(FORMAT, RING, clock, Time::ZERO);
    feeder.set_playing(true);
    let played = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let device = {
        let (played, stop) = (played.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let mut out = vec![0.0f32; 2 * 512];
            let (mut next, mut padded) = (0u64, 0u64);
            while !stop.load(Ordering::Acquire) {
                let out = &mut out[..2 * (32 + (xorshift(&mut seed) % 480) as usize)];
                callback.render(out, MS);
                for f in out.as_chunks::<2>().0 {
                    if f[0] == 0.0 {
                        padded += 1;
                        continue;
                    }
                    assert_eq!(*f, [value(next); 2], "after frame {next}");
                    next += 1;
                }
                played.store(next, Ordering::Release);
            }
            (next, padded)
        })
    };
    let fill = |buf: &mut Vec<f32>, first: u64, n: u64| {
        buf.clear();
        buf.extend((first..first + n).flat_map(|f| [value(f); 2]));
    };
    let (mut next, mut replaced, mut seed) = (0u64, 0u32, 0x2545_f491_4f6c_dd1du64);
    let mut buf = Vec::new();
    let started = std::time::Instant::now();
    while replaced < 3000 && started.elapsed() < std::time::Duration::from_secs(10) {
        let r = xorshift(&mut seed);
        if !r.is_multiple_of(3) {
            fill(&mut buf, next, feeder.space_frames() as u64);
            next += feeder.push(frames(next as i64), &buf).unwrap() as u64;
        }
        // From up to 30 ms behind what the device has played (the clock lags the device),
        // a replacement of up to two rings: often more than fits.
        let at = played.load(Ordering::Acquire).saturating_sub(r % 1440);
        fill(&mut buf, at, 1 + (r >> 16) % (2 * RING as u64));
        let taken = feeder.replace_queued(frames(at as i64), &buf).unwrap() as u64;
        if taken > 0 {
            next = at + taken;
            replaced += 1;
        }
        std::thread::yield_now();
    }
    stop.store(true, Ordering::Release);
    let (played, padded) = device.join().unwrap();
    assert!(replaced >= 100, "only {replaced} replacements");
    assert!(
        played > 20 * RING as u64,
        "played {played} frames, {padded} padded"
    );
}

#[test]
fn flushes_racing_the_callback_never_mix_old_and_new_audio() {
    // Real threads: a fake device renders periods of random length as fast as it can while
    // this thread seeks again and again, each time to a time far from the others, pushes
    // audio for it in a few pieces, and now and then pauses and plays. Every sample holds
    // its seek's number and its frame (zero is padding). The device checks that once it has
    // played a frame of one seek it never plays an earlier seek's, and that each seek's
    // audio plays from its first frame on, in order. This thread checks that right after
    // each seek the clock shows exactly the new time, and from then on never a time outside
    // the audio pushed for it: a period that raced the seek must not publish old positions.
    const SEEKS: u32 = 400;
    const PER_SEEK: u32 = 1 << 13;
    let value = |seek: u32, frame: u32| (seek * PER_SEEK + frame + 1) as f32;
    let clock = Arc::new(ClockCore::new(Time::ZERO, 1));
    let (mut feeder, mut callback) = Feeder::new(FORMAT, 2048, clock.clone(), Time::ZERO);
    feeder.set_playing(true);
    let stop = Arc::new(AtomicBool::new(false));
    let played = Arc::new(AtomicU64::new(0));
    let device = {
        let (stop, played) = (stop.clone(), played.clone());
        std::thread::spawn(move || {
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let mut out = vec![0.0f32; 2 * 512];
            let (mut seek, mut next) = (0u32, 0u32);
            while !stop.load(Ordering::Acquire) {
                let out = &mut out[..2 * (32 + (xorshift(&mut seed) % 480) as usize)];
                callback.render(out, MS);
                for f in out.as_chunks::<2>().0 {
                    if f[0] == 0.0 {
                        continue;
                    }
                    assert_eq!(f[0], f[1]);
                    let v = f[0] as u32 - 1;
                    let (s, frame) = (v / PER_SEEK, v % PER_SEEK);
                    if s != seek {
                        assert!(s > seek, "seek {s}'s audio after seek {seek}'s");
                        assert_eq!(frame, 0, "seek {s} started at frame {frame}");
                        (seek, next) = (s, 0);
                    }
                    assert_eq!(frame, next, "seek {s}");
                    next += 1;
                    played.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    let mut buf = Vec::new();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut moved = 0u32;
    let started = std::time::Instant::now();
    let mut k = 0;
    // At least SEEKS seeks, and on a loaded machine until the device has clearly run.
    while k < SEEKS
        || ((played.load(Ordering::Relaxed) < 10_000 || moved == 0)
            && k < 2000
            && started.elapsed() < std::time::Duration::from_secs(10))
    {
        k += 1;
        let to = Time::from_secs_int(i64::from(k) * 100);
        feeder.flush_to(to);
        assert_eq!(clock.now(), to, "seek {k} shows at once");
        let mut pushed = 0u32;
        for piece in 0..4 {
            if xorshift(&mut seed).is_multiple_of(16) {
                let playing = !feeder.is_playing();
                feeder.set_playing(playing);
            }
            let n = (feeder.space_frames() as u32)
                .min(PER_SEEK - pushed)
                .min(512 << piece);
            buf.clear();
            buf.extend((pushed..pushed + n).flat_map(|f| [value(k, f); 2]));
            pushed += feeder.push(to + frames(i64::from(pushed)), &buf).unwrap() as u32;
            for _ in 0..3 {
                let now = clock.now();
                assert!(
                    (to..=to + frames(i64::from(pushed))).contains(&now),
                    "seek {k}: the clock shows {now:?}, outside {to:?} + {pushed} frames"
                );
                moved += u32::from(now > to);
                std::thread::yield_now();
            }
        }
    }
    stop.store(true, Ordering::Release);
    device.join().unwrap();
    let played = played.load(Ordering::Relaxed);
    assert!(played > 10_000, "played only {played} frames");
    assert!(moved > 0, "the device never moved the clock between seeks");
}

#[test]
fn a_new_stream_on_the_same_clock_ignores_the_old_one() {
    // Recovery: the device is lost while playing, so the output opens a new stream (a new
    // feeder and callback) on the same clock, where the sound stopped. A period of the old
    // stream may still run, having read its commands before the end; it must not move the
    // clock, and the new stream carries on from the held time.
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..6u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    assert_eq!(
        rig.feeder.shared.report(OutputStatus::DeviceLost),
        (OutputStatus::Ok, OutputStatus::DeviceLost)
    );
    let at = rig.now(65 * MS);
    assert_eq!(at, ms(45));
    let (mut feeder, mut callback) = Feeder::new(FORMAT, RATE as usize, rig.clock.clone(), at);
    assert_eq!(feeder.shared().status(), OutputStatus::Ok);
    assert_eq!(rig.now(66 * MS), at);
    assert!(!rig.clock.is_running());

    let out = rig.period(70 * MS, PERIOD, 20 * MS);
    assert!(
        out.iter().all(|&s| s == 0.1),
        "the old stream played its own audio"
    );
    assert_eq!(rig.now(95 * MS), at, "but its clock write was dropped");

    let samples = numbered(0, 4800);
    assert_eq!(feeder.push(at, &samples).unwrap(), 4800);
    rig.at(100 * MS);
    feeder.set_playing(true);
    let mut out = vec![f32::NAN; PERIOD * 2];
    for p in 0..3u64 {
        rig.at((100 + 10 * p) * MS);
        callback.render(&mut out, 20 * MS);
        assert_eq!(out[0], (p as usize * PERIOD) as f32);
    }
    assert_eq!(rig.now(120 * MS), at);
    assert_eq!(rig.now(145 * MS), at + ms(25));
    assert_eq!(feeder.shared().underruns(), (0, 0));
}

#[test]
fn a_failed_reopen_gives_the_clock_back_to_the_old_stream() {
    // Reopening pauses the old stream, then a new stream at another rate takes the clock over
    // (a new feeder) before its device fails to start. The old stream must own the clock
    // again: held where the sound stopped, then moved on by its own periods at its own base
    // and rate once it plays.
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 24_000, 0.1);
    rig.feeder.set_playing(true);
    for p in 0..6u64 {
        rig.period(p * 10 * MS, PERIOD, 20 * MS);
    }
    let at = rig.now(65 * MS);
    assert_eq!(at, ms(45));
    rig.feeder.set_playing(false);
    let other = AudioFormat {
        sample_rate: 44_100,
        channels: 1,
    };
    let clock = rig.clock.clone();
    let opened = rig.feeder.reopen_with(|| {
        // The new stream's feeder exists for a moment, then its device refuses to start.
        let _new = Feeder::new(other, 4410, clock, ms(3_000));
        Err::<(), _>(AudioError::Device("refused".into()))
    });
    assert!(matches!(opened, Err(AudioError::Device(_))), "{opened:?}");
    assert_eq!(rig.now(66 * MS), at);
    assert!(!rig.clock.is_running());
    assert_eq!(
        rig.clock.read().0.ticks_per_sec,
        i64::from(RATE) * SUBFRAMES
    );

    // While paused the old stream plays silence and leaves its audio queued.
    let out = rig.period(80 * MS, PERIOD, 20 * MS);
    assert!(out.iter().all(|&s| s == 0.0));
    assert_eq!(rig.now(95 * MS), at);

    // The device kept the 15 ms it had queued (45..60 ms) across the pause, so periods after
    // play are heard 35 ms later, in line with the held position.
    rig.at(100 * MS);
    rig.feeder.set_playing(true);
    for p in 0..3u64 {
        let out = rig.period((100 + 10 * p) * MS, PERIOD, 35 * MS);
        assert!(out.iter().all(|&s| s == 0.1), "the old audio plays on");
    }
    assert_eq!(rig.now(120 * MS), at);
    assert_eq!(rig.now(145 * MS), at + ms(25));
    assert_eq!(rig.feeder.shared().underruns(), (0, 0));

    // A reopen that succeeds hands the clock to the new stream, as before.
    rig.feeder.set_playing(false);
    let at = rig.now(150 * MS);
    let clock = rig.clock.clone();
    let (mut feeder, _callback) = rig
        .feeder
        .reopen_with(|| Ok(Feeder::new(other, 4410, clock, at)))
        .unwrap();
    assert_eq!(rig.now(151 * MS), at);
    assert_eq!(rig.clock.read().0.ticks_per_sec, 44_100 * SUBFRAMES);
    feeder.flush_to(ms(500));
    assert_eq!(rig.now(152 * MS), ms(500));
}

#[test]
fn flush_while_paused_moves_the_held_clock() {
    let mut rig = Rig::new(RATE as usize);
    rig.at(5 * MS);
    rig.feeder.flush_to(Time::from_secs_int(3));
    assert_eq!(rig.now(5 * MS), Time::from_secs_int(3));
    assert_eq!(rig.now(500 * MS), Time::from_secs_int(3));
    assert!(!rig.feeder.shared.clock.is_running());
}

#[test]
fn gaps_are_silent_and_overlaps_are_skipped() {
    let mut rig = Rig::new(RATE as usize);
    assert_eq!(rig.push(Time::ZERO, 100, 0.1), 100);
    assert_eq!(rig.push(frames(150), 100, 0.2), 100);
    // Starts 10 frames before the buffered end: those 10 are skipped.
    assert_eq!(rig.push(frames(240), 20, 0.3), 20);
    // Entirely before the buffered end: all consumed, nothing written.
    assert_eq!(rig.push(frames(0), 50, 0.9), 50);
    assert_eq!(rig.feeder.buffered_frames(), 260);

    rig.feeder.set_playing(true);
    let out = rig.period(0, 260, MS);
    let left: Vec<f32> = out.iter().step_by(2).copied().collect();
    assert!(left[..100].iter().all(|&s| s == 0.1));
    assert!(left[100..150].iter().all(|&s| s == 0.0));
    assert!(left[150..250].iter().all(|&s| s == 0.2));
    assert!(left[250..].iter().all(|&s| s == 0.3));
}

#[test]
fn push_stops_when_full_and_resumes_after_a_gap_fill() {
    let mut rig = Rig::new(1000);
    assert_eq!(rig.push(Time::ZERO, 1500, 0.1), 1000);
    assert_eq!(rig.feeder.space_frames(), 0);
    assert_eq!(rig.push(frames(1000), 10, 0.1), 0);
    rig.feeder.set_playing(true);
    rig.period(0, 400, MS);
    assert_eq!(rig.push(frames(1000), 500, 0.1), 400);
    // A gap bigger than the free space fills what it can and consumes nothing yet.
    rig.period(10 * MS, 300, MS);
    assert_eq!(rig.push(frames(2000), 10, 0.1), 0);
    assert_eq!(rig.feeder.next_time(), frames(1700));
    assert_eq!(
        rig.feeder
            .push(Time::ZERO, &[0.0; 3])
            .unwrap_err()
            .to_string(),
        "3 samples is not a whole number of 2-channel frames"
    );
}

#[test]
fn converts_to_integer_device_formats() {
    let Rig {
        mut feeder,
        mut callback,
        ..
    } = Rig::new(1000);
    feeder.push(Time::ZERO, &[0.5, -0.5, 1.0, -1.0]).unwrap();
    feeder.set_playing(true);
    let mut out = [7i16; 6];
    callback.render(&mut out, MS);
    assert_eq!(out, [16384, -16384, i16::MAX, i16::MIN, 0, 0]);
    let mut out = [7u16; 2];
    callback.render(&mut out, MS);
    assert_eq!(out, [32768, 32768]);
}

#[test]
fn finish_runs_dry_without_underruns() {
    let mut rig = Rig::new(1000);
    rig.push(Time::ZERO, 100, 0.1);
    rig.feeder.finish();
    rig.feeder.set_playing(true);
    rig.period(0, PERIOD, MS);
    rig.period(10 * MS, PERIOD, MS);
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
    // Pushing again re-arms underrun counting.
    rig.push(frames(100), 100, 0.1);
    rig.period(20 * MS, PERIOD, MS);
    assert_eq!(rig.feeder.shared.underruns(), (1, 380));
}

#[test]
fn a_final_partial_block_plays_and_the_clock_holds_at_its_end() {
    // The last chunk of a timeline is shorter than a period: its frames play, the rest of
    // the period is padding that isn't an underrun, and the clock stops at the last frame.
    let mut rig = Rig::new(RATE as usize);
    rig.push(Time::ZERO, 960 + 123, 0.4);
    rig.feeder.finish();
    rig.feeder.set_playing(true);
    rig.period(0, PERIOD, 20 * MS);
    rig.period(10 * MS, PERIOD, 20 * MS);
    let out = rig.period(20 * MS, PERIOD, 20 * MS);
    assert!(out[..123 * 2].iter().all(|&s| s == 0.4));
    assert!(out[123 * 2..].iter().all(|&s| s == 0.0));
    let end = frames(960 + 123);
    assert_eq!(rig.now(200 * MS), end);
    assert_eq!(rig.feeder.shared.underruns(), (0, 0));
}

#[test]
fn jittery_callbacks_keep_the_clock_close_and_monotonic() {
    let mut rig = Rig::new(RATE as usize * 2);
    rig.push(Time::ZERO, 90_000, 0.0);
    rig.feeder.set_playing(true);
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rand = move |range: u64| xorshift(&mut seed) % range;
    let device_latency = 30 * MS;
    let mut worst = Time::ZERO;
    for p in 0..180u64 {
        // The device asks for frame p * 480, heard at exactly 10p ms + latency. The callback
        // runs up to 3 ms late, and its latency report is off by up to ±20 µs.
        let heard_ns = p * 10 * MS + device_latency;
        let callback_ns = p * 10 * MS + rand(3 * MS);
        let noise = rand(40_000) as i64 - 20_000;
        let latency = (heard_ns as i64 - callback_ns as i64 + noise) as u64;
        rig.period(callback_ns, PERIOD, latency);
        // Readings before the next period, in time order.
        let mut offsets = [0; 4].map(|_: u64| rand(10 * MS - 3 * MS));
        offsets.sort_unstable();
        for offset in offsets {
            let now = callback_ns + offset;
            let got = rig.now(now);
            let truth = Time::from_seconds(Rational::new(
                (now as i64 - device_latency as i64).max(0),
                1_000_000_000,
            ));
            worst = worst.max((got - truth).abs());
        }
    }
    assert!(worst <= us(45), "worst error {worst:?}");
}

#[test]
fn concurrent_reader_never_sees_the_clock_step_back() {
    // Real time, real threads: a fake device thread renders 1 ms periods while a reader
    // hammers the clock. The device plays at the sample rate whatever the thread's timer
    // resolution (sleeps can last 15.6 ms on Windows): each wakeup renders every period due
    // in the next 30 ms, with the latency until it is heard, like a real device queue.
    let clock = Arc::new(ClockCore::new(Time::ZERO, 1));
    let (mut feeder, mut callback) = Feeder::new(FORMAT, RATE as usize, clock.clone(), Time::ZERO);
    feeder.push(Time::ZERO, &vec![0.0; 48_000 * 2]).unwrap();
    feeder.set_playing(true);
    let stop = Arc::new(AtomicBool::new(false));
    let device = {
        let stop = stop.clone();
        let clock = clock.clone();
        std::thread::spawn(move || {
            const QUEUE_NS: u64 = 30 * MS;
            let mut out = vec![0.0f32; 96];
            let start = clock.now_ns();
            let mut rendered = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let now = clock.now_ns();
                loop {
                    let heard = start + QUEUE_NS + rendered * 1_000_000_000 / u64::from(RATE);
                    if heard > now + QUEUE_NS {
                        break;
                    }
                    callback.render(&mut out, heard.saturating_sub(now));
                    rendered += (out.len() / 2) as u64;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        })
    };
    let mut last = Time::ZERO;
    let start = std::time::Instant::now();
    let mut reads = 0u64;
    // At least 150 ms, and on a loaded machine until the clock has clearly moved.
    while start.elapsed() < std::time::Duration::from_millis(150)
        || (last <= ms(50) && start.elapsed() < std::time::Duration::from_secs(3))
    {
        let t = clock.now();
        assert!(t >= last, "{last:?} -> {t:?}");
        last = t;
        reads += 1;
    }
    stop.store(true, Ordering::Relaxed);
    device.join().unwrap();
    assert!(
        last > ms(50),
        "clock barely moved: {last:?} after {reads} reads"
    );
}

#[test]
fn line_lo_is_the_previous_position() {
    // After an underrun the new anchor lies in the future; readers hold at the last real
    // frame instead of extrapolating back.
    let line = Line {
        anchor_ns: 100 * MS,
        anchor_pos: 4800 * SUBFRAMES,
        lo: 4800 * SUBFRAMES,
        hi: 5280 * SUBFRAMES,
        ..Line::held(Time::ZERO, i64::from(RATE) * SUBFRAMES, 0, 0, true)
    };
    assert_eq!(line.position_at(90 * MS), 4800 * SUBFRAMES);
}

#[test]
fn commands_read_back_whole() {
    let commands = Commands::new(Command::default());
    let c = Command {
        generation: 7,
        playing: true,
        plays: 3,
        flushes: 2,
        flush_swaps: 1,
        swaps: 4,
        swap_pos: u64::MAX - 5,
        swap_frame: -12,
        staged: 5,
        fence: 99,
    };
    commands.publish(c);
    assert_eq!(commands.read(), Some(c));
}

trait AbsLe {
    fn abs(self) -> Time;
    fn abs_le(self, bound: Time) -> bool;
}

impl AbsLe for Time {
    fn abs(self) -> Time {
        if self.is_negative() { -self } else { self }
    }
    fn abs_le(self, bound: Time) -> bool {
        AbsLe::abs(self) <= bound
    }
}

#[test]
fn the_callback_and_the_feeder_allocate_nothing() {
    // Every path of a period (playing, padding, replacing, after a flush, paused, integer
    // output) and every feeder call, counted on this thread.
    let mut rig = Rig::new(4800);
    let block = numbered(0, PERIOD);
    let mut out = vec![0.0f32; PERIOD * 2];
    let mut ints = vec![0i16; PERIOD * 2];
    rig.feeder.set_playing(true);
    let (allocs, frees) = crate::alloc_count::counted(|| {
        for p in 0..60u64 {
            rig.at(p * 10 * MS);
            let next = rig.feeder.next_time();
            rig.feeder.push(next, &block).unwrap();
            rig.callback.render(&mut out, 20 * MS);
            rig.callback.render(&mut ints, 20 * MS);
            match p % 10 {
                3 => {
                    let at = rig.clock.now();
                    rig.feeder.replace_queued(at, &block).unwrap();
                }
                5 => rig.feeder.finish(),
                7 => rig.feeder.flush_to(Time::from_secs_int(p as i64)),
                9 => {
                    rig.feeder.set_playing(false);
                    rig.callback.render(&mut out, 20 * MS);
                    rig.feeder.set_playing(true);
                }
                _ => {}
            }
            std::hint::black_box((rig.clock.now(), rig.feeder.buffered_frames()));
        }
    });
    assert_eq!((allocs, frees), (0, 0));
    assert_eq!(rig.feeder.shared.contended(), 0);
}

/// A device in simulated time, a little off the clock's idea of its rate. Paused, it keeps
/// what it had taken and plays that first when it goes on.
struct Simulated {
    now: u64,
    /// When the end of what it took is heard, while it runs; how long that is, while paused.
    end: u64,
    /// The periods taken and not yet over: when they are heard, what they hold, and the
    /// flushes before them.
    taken: std::collections::VecDeque<(u64, Vec<f32>, u32)>,
    running: bool,
}

/// Plays, pauses, seeks, edits, renames, starves and drifts at random for `periods` periods of
/// a device, and checks after each step that what it is given is the right sound, without a
/// gap or a repeat, and that the clock names the sound that is heard.
fn play_at_random(mut seed: u64, periods: u32) {
    /// 480 frames, on a device whose clock is 200 ppm slow.
    const PERIOD_NS: u64 = 10 * MS + 2_000;
    /// Frame numbers fit an `f32` exactly.
    const WRAP: i64 = 8_000_000;
    let mut rand = move |range: u64| xorshift(&mut seed) % range;
    let mut rig = Rig::new(24_000);
    let mut device = Simulated {
        now: 0,
        end: 0,
        taken: Default::default(),
        running: false,
    };
    // Every sample holds its place in the sound and which edit it belongs to. `renamed`: how
    // much later than its place it is heard by now.
    let (mut renamed, mut version, mut flushes) = (0i64, 1u32, 0u32);
    // The place after the last real sample of `out`.
    let last_place = |out: &[f32]| {
        let (frames, _) = out.as_chunks::<2>();
        let last = frames.iter().rfind(|f| f[0] != 0.0)?;
        Some(i64::from(last[0] as i32))
    };
    let sound = |start: i64, n: usize, renamed: i64, version: u32| -> Vec<f32> {
        (0..n as i64)
            .flat_map(|i| {
                let place = (start + i - renamed).rem_euclid(WRAP) + 1;
                [place as f32, version as f32]
            })
            .collect()
    };
    // The next frame to push, and the next the device must get.
    let (mut next, mut due) = (0i64, 0i64);
    let mut since_play = 0u32;
    // The place after the last real sample heard since the flush, for the hold after it.
    let mut heard_to: Option<i64> = None;
    let mut feeding = true;
    let mut worst = Time::ZERO;
    let mut done = 0;
    let hours = 3 * 3600 * i64::from(RATE);
    while done < periods {
        match rand(400) {
            0 | 1 if device.running => {
                rig.at(device.now);
                rig.feeder.set_playing(false);
                device.end -= device.now;
                for p in &mut device.taken {
                    p.0 = p.0.wrapping_sub(device.now);
                }
                device.running = false;
            }
            2 => {
                let to = rand(hours as u64) as i64;
                rig.at(device.now);
                rig.feeder.flush_to(frames(to));
                (next, due) = (to, to);
                (flushes, version) = (flushes + 1, version + 1);
                heard_to = None;
                rig.last = frames(to);
                assert_eq!(rig.now(device.now), frames(to));
            }
            3 => {
                let by = rand(20_000) as i64;
                rig.at(device.now);
                rig.feeder.shift(frames(by));
                (renamed, next, due) = (renamed + by, next + by, due + by);
            }
            4..12 => {
                // An edit: from the speaker on, as the player does it.
                let heard = rig
                    .now(device.now)
                    .to_ticks(TimeBase::new(1, i64::from(RATE)), Rounding::Down);
                if heard < next {
                    let new = sound(heard, (next - heard) as usize, renamed, version + 1);
                    let n = rig.feeder.replace_queued(frames(heard), &new).unwrap();
                    if n > 0 {
                        version += 1;
                        next = heard + n as i64;
                    }
                }
            }
            12..16 => feeding = !feeding,
            _ => {}
        }
        if !device.running && rand(3) == 0 {
            device.now += rand(2000) * MS;
            rig.at(device.now);
            rig.feeder.set_playing(true);
            device.end += device.now;
            for p in &mut device.taken {
                p.0 = p.0.wrapping_add(device.now);
            }
            device.running = true;
            since_play = 0;
        }
        if feeding && rig.feeder.buffered_frames() < 6000 {
            let n = 960 + rand(2000) as usize;
            let new = sound(next, n, renamed, version);
            next += rig.feeder.push(frames(next), &new).unwrap() as i64;
        }
        if !device.running {
            continue;
        }
        // The next period, up to 3 ms late, taken while 20 to 30 ms are still to be heard.
        done += 1;
        since_play += 1;
        device.now = device
            .now
            .max((device.end + rand(3 * MS)).saturating_sub(30 * MS));
        let heard_ns = device.end.max(device.now);
        let noise = rand(40_000);
        let out = rig.period(device.now, PERIOD, heard_ns - device.now + noise);
        let mut dry = false;
        for frame in out.as_chunks::<2>().0 {
            if frame[0] == 0.0 {
                dry = true;
                continue;
            }
            assert!(!dry, "sound after silence within a period");
            assert_eq!(frame[0], ((due - renamed).rem_euclid(WRAP) + 1) as f32);
            assert_eq!(
                frame[1], version as f32,
                "sound from before an edit or a seek"
            );
            due += 1;
        }
        device.taken.push_back((heard_ns, out, flushes));
        device.end = heard_ns + PERIOD_NS;
        // Look at the clock a few times before the next one.
        for _ in 0..3 {
            device.now += rand(2 * MS);
            let now = device.now;
            let clock = rig.now(now);
            while device.taken.front().is_some_and(|p| p.0 + PERIOD_NS <= now) {
                let (_, out, of) = device.taken.pop_front().unwrap();
                if of == flushes {
                    heard_to = last_place(&out).or(heard_to);
                }
            }
            // What is at the speaker: a place in the sound, or silence after one.
            let Some((from, out, of)) = device.taken.front().filter(|p| p.0 <= now) else {
                continue;
            };
            if *of != flushes {
                continue;
            }
            let at = ((now - from) as usize * PERIOD / PERIOD_NS as usize).min(PERIOD - 1);
            let place = match out[2 * at] {
                0.0 => last_place(&out[..2 * at]).or(heard_to),
                p => Some(i64::from(p as i32) - 1),
            };
            let Some(place) = place else { continue };
            // The clock's own idea of the turn of the frame numbers.
            let clock_frame = clock.to_ticks(TimeBase::new(1, i64::from(RATE)), Rounding::Down);
            let off = (place + renamed - clock_frame + WRAP / 2).rem_euclid(WRAP) - WRAP / 2;
            // Never ahead of the sound; behind only until the device's timing has settled.
            assert!(off >= -4, "{off} frames ahead at {now}");
            if since_play > MAX_SETTLE_PERIODS + 4 {
                assert!(off <= 4, "{off} frames behind at {now}");
                worst = worst.max(frames(off.abs()));
            }
        }
    }
    assert_eq!(rig.feeder.shared.contended(), 0);
    assert!(worst <= frames(4));
}

#[test]
fn whatever_happens_the_clock_names_the_sound_that_is_heard() {
    for seed in 1..=20 {
        play_at_random(seed * 0x9e37_79b9, 2_000);
    }
}
