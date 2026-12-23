//! The waveform service with synthetic audio: exact peaks, decode-once, the disk cache and
//! its invalidation, power profiles, priorities, cancellation and progress.

mod common;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::*;
use fc_core::{Rational, Time};
use fc_media::AudioFormat;
use fc_waveform::summary::{peak_value, quantize_peak};
use fc_waveform::{
    Channels, WAVEFORM_DIR, WaveformEvent, WaveformOptions, WaveformPriority, WaveformService,
    WaveformSpec,
};

fn t(samples: i64) -> Time {
    Time::from_seconds(Rational::new(samples, 48_000))
}

/// A spec with the format a probe would report, so no probe is needed.
fn spec(path: &std::path::Path) -> WaveformSpec {
    WaveformSpec {
        format: Some(AudioFormat::STEREO_48K),
        ..WaveformSpec::new(path, 0)
    }
}

fn cache_files(dir: &TempDir) -> usize {
    std::fs::read_dir(dir.join(WAVEFORM_DIR))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn tones_are_summarized_exactly() {
    let dir = TempDir::new("tones");
    let fake = FakeProvider::new("1");
    let path = dir.join("tones.mov");
    let synth = Synth::tones(3);
    fake.add(&path, synth.clone());
    let (service, rx) = WaveformService::new(fake.registry(), None, &plugged_in());
    // No format given: the service probes for it.
    let ticket = service.request(WaveformSpec::new(&path, 0), WaveformPriority::Visible);
    let (w, cached) = ready(&rx, ticket.id());
    assert!(!cached);
    assert_eq!(w.start(), aac_start());
    assert_eq!(w.frames(), synth.frames);
    assert_eq!(w.duration(), Time::from_secs_int(3));
    assert_eq!(w.end(), aac_start() + Time::from_secs_int(3));
    assert_eq!(w.format(), AudioFormat::STEREO_48K);

    // Every base bucket of both channels is the exact quantized min and max of its samples.
    for c in 0..2u16 {
        for (i, b) in w.buckets(0, c).iter().enumerate() {
            let a = i as u64 * 256;
            let samples: Vec<f32> = (a..(a + 256).min(synth.frames))
                .map(|n| (synth.signal)(n, usize::from(c)))
                .collect();
            let lo = samples.iter().copied().fold(f32::INFINITY, f32::min);
            let hi = samples.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            assert_eq!(
                (b.min, b.max),
                (quantize_peak(lo), quantize_peak(hi)),
                "channel {c} bucket {i}"
            );
        }
    }

    // The tones' own peaks: the sine hits ±amplitude exactly every 48 samples. Ranges are
    // whole buckets (256 samples) inside the quiet part and the burst (48000..72000).
    let step = 1.0 / 32767.0;
    let quiet = w
        .peak(aac_start()..aac_start() + t(187 * 256), Channels::One(0))
        .unwrap();
    assert!((quiet.max - 0.5).abs() <= step && (quiet.min + 0.5).abs() <= step);
    let burst = w
        .peak(
            aac_start() + t(188 * 256)..aac_start() + t(281 * 256),
            Channels::One(0),
        )
        .unwrap();
    assert!((burst.max - 0.9).abs() <= step && (burst.min + 0.9).abs() <= step);
    let square = w.peak(w.start()..w.end(), Channels::One(1)).unwrap();
    assert!((square.max - 0.25).abs() <= step && (square.min + 0.25).abs() <= step);
    // RMS: a sine's is amplitude/√2, a square's its amplitude.
    assert!(
        (quiet.rms - 0.5 / 2f32.sqrt()).abs() < 1e-3,
        "{}",
        quiet.rms
    );
    assert!(
        (burst.rms - 0.9 / 2f32.sqrt()).abs() < 1e-3,
        "{}",
        burst.rms
    );
    assert!((square.rms - 0.25).abs() < 1e-4, "{}", square.rms);
    // All channels together: the louder channel's peaks.
    let all = w.peak(w.start()..w.end(), Channels::All).unwrap();
    assert_eq!((all.min, all.max), (burst.min, burst.max));

    // One column per bucket, timed from the stream's start, is the buckets themselves
    // (3 s is 562.5 buckets; take the whole ones).
    let whole = synth.frames / 256;
    let cols = w.peaks(
        w.start()..w.start() + t(whole as i64 * 256),
        whole as u32,
        Channels::One(0),
    );
    for (col, b) in cols.iter().zip(w.buckets(0, 0)) {
        assert_eq!(col.unwrap().max, peak_value(b.max));
    }
    // Before the first sample there is nothing, even though the file starts at zero.
    assert_eq!(w.peak(Time::ZERO..aac_start(), Channels::All), None);
    // Loud parts are louder at every zoom: per-second columns.
    let secs = w.peaks(
        aac_start()..aac_start() + t(48_000 * 3),
        6,
        Channels::One(0),
    );
    let rms: Vec<f32> = secs.iter().map(|c| c.unwrap().rms).collect();
    assert!(rms[2] > rms[0] * 1.7 && rms[2] > rms[4] * 1.7, "{rms:?}");
    service.wait_idle();
    assert_eq!(service.threads(), 0);
}

#[test]
fn requests_for_one_stream_decode_it_once() {
    let dir = TempDir::new("once");
    let fake = FakeProvider::new("1");
    let path = dir.join("a.mov");
    fake.add(&path, Synth::tones(2));
    let opened = fake.on_open();
    fake.gate.close();
    let (service, rx) = WaveformService::new(fake.registry(), None, &plugged_in());
    let first = service.request(spec(&path), WaveformPriority::Visible);
    opened.recv_timeout(Duration::from_secs(10)).unwrap();
    // While the first decodes, more requests for the same stream join it.
    let second = service.request(spec(&path), WaveformPriority::Visible);
    let third = service.request(spec(&path), WaveformPriority::Background);
    fake.gate.open();
    let mut got = Vec::new();
    for _ in 0..3 {
        match next_result(&rx) {
            WaveformEvent::Ready {
                ticket,
                waveform,
                cached,
            } => {
                assert!(!cached);
                got.push((ticket, waveform));
            }
            other => panic!("{other:?}"),
        }
    }
    got.sort_by_key(|g| g.0);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        [first.id(), second.id(), third.id()]
    );
    assert!(Arc::ptr_eq(&got[0].1, &got[1].1) && Arc::ptr_eq(&got[0].1, &got[2].1));
    assert_eq!(fake.opens(&path), 1);

    // Held summaries answer repeat requests from memory, with no cache configured.
    let again = service.request(spec(&path), WaveformPriority::Visible);
    let (w, cached) = ready(&rx, again.id());
    assert!(cached && Arc::ptr_eq(&w, &got[0].1));
    assert_eq!(fake.opens(&path), 1);

    // Once nobody holds it and nothing is on disk, it is decoded again.
    drop((w, got));
    let last = service.request(spec(&path), WaveformPriority::Visible);
    assert!(!ready(&rx, last.id()).1);
    assert_eq!(fake.opens(&path), 2);
}

#[test]
fn disk_cache_round_trips_and_follows_the_file_and_provider() {
    let dir = TempDir::new("cache");
    let cache = TempDir::new("cache-dir");
    let fake = FakeProvider::new("1");
    let path = dir.join("a.mov");
    fake.add(&path, Synth::tones(2));

    let first = {
        let (service, rx) =
            WaveformService::new(fake.registry(), Some(cache.path()), &plugged_in());
        let ticket = service.request(spec(&path), WaveformPriority::Visible);
        let (w, cached) = ready(&rx, ticket.id());
        assert!(!cached);
        (*w).clone()
    };
    assert_eq!(fake.opens(&path), 1);
    assert_eq!(cache_files(&cache), 1);

    // A new service (as after a restart) reads it back unchanged without decoding.
    let (service, rx) = WaveformService::new(fake.registry(), Some(cache.path()), &plugged_in());
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    let (w, cached) = ready(&rx, ticket.id());
    assert!(cached);
    assert_eq!(*w, first);
    assert_eq!(fake.opens(&path), 1);
    drop(w);

    // The file changes size: decoded again, and the new summary replaces the old.
    std::fs::write(&path, b"fake audio, edited").unwrap();
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    assert!(!ready(&rx, ticket.id()).1);
    assert_eq!(fake.opens(&path), 2);
    assert_eq!(cache_files(&cache), 1);

    // Only the modified time changes: decoded again.
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    drop(file);
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    assert!(!ready(&rx, ticket.id()).1);
    assert_eq!(fake.opens(&path), 3);
    // And cached from then on.
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    assert!(ready(&rx, ticket.id()).1);
    assert_eq!(fake.opens(&path), 3);

    // A provider update may decode differently: decoded again.
    let updated = FakeProvider::new("2");
    updated.add(&path, Synth::tones(2));
    let (service, rx) = WaveformService::new(updated.registry(), Some(cache.path()), &plugged_in());
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    assert!(!ready(&rx, ticket.id()).1);
    assert_eq!(updated.opens(&path), 1);
    assert_eq!(cache_files(&cache), 1);
}

#[test]
fn battery_runs_visible_requests_and_holds_background_ones() {
    let dir = TempDir::new("battery");
    let fake = FakeProvider::new("1");
    let (a, b) = (dir.join("a.mov"), dir.join("b.mov"));
    fake.add(&a, Synth::tones(1));
    fake.add(&b, Synth::tones(1));
    let (service, rx) = WaveformService::new(fake.registry(), None, &on_battery());

    let background = service.request(spec(&a), WaveformPriority::Background);
    service.wait_idle();
    assert_eq!((service.queued(), service.threads()), (1, 0));
    assert!(rx.try_recv().is_err());

    let visible = service.request(spec(&b), WaveformPriority::Visible);
    ready(&rx, visible.id());
    service.wait_idle();
    assert_eq!(service.queued(), 1);
    assert_eq!(fake.opens(&a), 0);

    // Plugged in, but a playback frame is at risk: still held.
    service.set_background_paused(true);
    service.set_power_profile(&plugged_in());
    service.wait_idle();
    assert_eq!((service.queued(), fake.opens(&a)), (1, 0));
    service.set_background_paused(false);
    ready(&rx, background.id());
    service.wait_idle();
    assert_eq!((service.queued(), service.threads()), (0, 0));
}

#[test]
fn visible_first_then_background_with_promotion_and_cancel() {
    let dir = TempDir::new("order");
    let fake = FakeProvider::new("1");
    let paths: Vec<_> = (0..5).map(|i| dir.join(&format!("{i}.mov"))).collect();
    for p in &paths {
        fake.add(p, Synth::tones(1));
    }
    let opened = fake.on_open();
    fake.gate.close();
    let (service, rx) = WaveformService::new(fake.registry(), None, &one_at_a_time_on_battery());
    let t0 = service.request(spec(&paths[0]), WaveformPriority::Visible);
    opened.recv_timeout(Duration::from_secs(10)).unwrap();
    // The only visible worker is busy and background work is held; these wait.
    let t1 = service.request(spec(&paths[1]), WaveformPriority::Background);
    let t2 = service.request(spec(&paths[2]), WaveformPriority::Background);
    let t3 = service.request(spec(&paths[3]), WaveformPriority::Background);
    let t4 = service.request(spec(&paths[4]), WaveformPriority::Visible);
    assert_eq!(service.queued(), 4);
    t2.set_priority(WaveformPriority::Visible); // scrolled into view: ahead of t4
    t3.cancel();
    assert_eq!(service.queued(), 3);
    fake.gate.open();
    let order: Vec<u64> = (0..3).map(|_| next_result(&rx).ticket()).collect();
    assert_eq!(order, [t0.id(), t2.id(), t4.id()]);
    service.wait_idle();
    assert_eq!(service.queued(), 1);
    // Plugged in, the background job runs.
    service.set_power_profile(&one_at_a_time());
    assert_eq!(next_result(&rx).ticket(), t1.id());
    service.wait_idle();
    assert!(rx.try_recv().is_err());
    assert_eq!(fake.opens(&paths[3]), 0);
}

/// Visible requests have workers of their own: one starts while background jobs fill
/// every background worker.
#[test]
fn visible_requests_never_wait_for_background_work() {
    let dir = TempDir::new("inversion");
    let fake = FakeProvider::new("1");
    let (a, b) = (dir.join("a.mov"), dir.join("b.mov"));
    fake.add(&a, Synth::tones(1));
    fake.add(&b, Synth::tones(1));
    let opened = fake.on_open();
    fake.gate.close();
    let (service, rx) = WaveformService::new(fake.registry(), None, &one_at_a_time());
    let background = service.request(spec(&a), WaveformPriority::Background);
    assert_eq!(opened.recv_timeout(Duration::from_secs(10)).unwrap(), a);
    let visible = service.request(spec(&b), WaveformPriority::Visible);
    // Starts while the background job is still decoding.
    assert_eq!(opened.recv_timeout(Duration::from_secs(10)).unwrap(), b);
    fake.gate.open();
    let mut got = [next_result(&rx).ticket(), next_result(&rx).ticket()];
    got.sort();
    assert_eq!(got, [background.id(), visible.id()]);
    service.wait_idle();
    assert_eq!(service.threads(), 0);
}

/// Background work stops at once when it is held, not after the job: a decoding background
/// job parks after its current block and continues where it was.
#[test]
fn running_background_jobs_park_while_background_work_is_held() {
    let dir = TempDir::new("park");
    let fake = FakeProvider::new("1");
    let paths: Vec<_> = (0..5).map(|i| dir.join(&format!("{i}.mov"))).collect();
    for p in &paths {
        fake.add(p, Synth::tones(20));
    }
    fake.add(&paths[1], Synth::tones(1));
    let (service, rx) = WaveformService::new(fake.registry(), None, &one_at_a_time());

    // Started, then a playback frame is at risk: it parks after its current block.
    let opened = fake.on_open();
    fake.gate.close();
    let background = service.request(spec(&paths[0]), WaveformPriority::Background);
    opened.recv_timeout(Duration::from_secs(10)).unwrap();
    service.set_background_paused(true);
    fake.gate.open();
    service.wait_idle();
    assert_eq!(service.threads(), 1, "parked, not exited");
    assert!(rx.try_recv().is_err());
    // Visible work runs beside it.
    let visible = service.request(spec(&paths[1]), WaveformPriority::Visible);
    ready(&rx, visible.id());
    // Allowed again: it finishes without starting over.
    service.set_background_paused(false);
    assert!(!ready(&rx, background.id()).1);
    assert_eq!(fake.opens(&paths[0]), 1);
    service.wait_idle();
    assert_eq!(service.threads(), 0);

    // Unplugged mid-decode: parks; raising the ticket to visible lets it finish.
    let park = |path: &std::path::Path| {
        service.set_power_profile(&plugged_in());
        let opened = fake.on_open();
        fake.gate.close();
        let ticket = service.request(spec(path), WaveformPriority::Background);
        opened.recv_timeout(Duration::from_secs(10)).unwrap();
        service.set_power_profile(&on_battery());
        fake.gate.open();
        service.wait_idle();
        assert_eq!(service.threads(), 1);
        ticket
    };
    let raised = park(&paths[2]);
    raised.set_priority(WaveformPriority::Visible);
    assert!(!ready(&rx, raised.id()).1);
    assert_eq!(fake.opens(&paths[2]), 1);

    // Parked, then cancelled: it stops, says nothing and leaves no thread.
    let cancelled = park(&paths[3]);
    cancelled.cancel();
    service.wait_idle();
    assert_eq!(service.threads(), 0);
    assert!(rx.try_recv().is_err());

    // Dropping the service stops a parked job: its worker exits, which closes the channel.
    let dropped = park(&paths[4]);
    drop((dropped, raised, cancelled, background, visible, service));
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(10)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn a_panicking_provider_fails_its_requests_without_hanging() {
    let dir = TempDir::new("panic");
    let fake = FakeProvider::new("1");
    let (bad, good) = (dir.join("bad.mov"), dir.join("good.mov"));
    let signal: common::Signal = Arc::new(|n, _| {
        assert!(n < 5000, "a decoder bug");
        0.1
    });
    fake.add(
        &bad,
        Synth {
            signal,
            ..Synth::tones(1)
        },
    );
    fake.add(&good, Synth::tones(1));
    let (service, rx) = WaveformService::new(fake.registry(), None, &plugged_in());
    let a = service.request(spec(&bad), WaveformPriority::Visible);
    let b = service.request(spec(&bad), WaveformPriority::Visible);
    let mut failed = Vec::new();
    for _ in 0..2 {
        match next_result(&rx) {
            WaveformEvent::Failed { ticket, error } => {
                assert!(error.contains("panicked"), "{error}");
                failed.push(ticket);
            }
            other => panic!("{other:?}"),
        }
    }
    failed.sort();
    assert_eq!(failed, [a.id(), b.id()]);
    service.wait_idle();
    assert_eq!(service.threads(), 0);
    // The service still works.
    let ok = service.request(spec(&good), WaveformPriority::Visible);
    ready(&rx, ok.id());
}

#[test]
fn cancelling_a_running_job_stops_it_and_caches_nothing() {
    let dir = TempDir::new("cancel");
    let cache = TempDir::new("cancel-cache");
    let fake = FakeProvider::new("1");
    let path = dir.join("long.mov");
    fake.add(&path, Synth::tones(60));
    let opened = fake.on_open();
    fake.gate.close();
    let (service, rx) = WaveformService::new(fake.registry(), Some(cache.path()), &plugged_in());
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    opened.recv_timeout(Duration::from_secs(10)).unwrap();
    ticket.cancel();
    fake.gate.open();
    service.wait_idle();
    assert!(rx.try_recv().is_err());
    assert_eq!(cache_files(&cache), 0);

    // A later request starts a fresh job.
    let again = service.request(spec(&path), WaveformPriority::Visible);
    assert!(!ready(&rx, again.id()).1);
    assert_eq!(fake.opens(&path), 2);
    assert_eq!(cache_files(&cache), 1);

    // Cancelling one of two tickets keeps the job for the other.
    fake.gate.close();
    let other = dir.join("other.mov");
    fake.add(&other, Synth::tones(1));
    let a = service.request(spec(&other), WaveformPriority::Visible);
    let b = service.request(spec(&other), WaveformPriority::Visible);
    a.cancel();
    fake.gate.open();
    ready(&rx, b.id());
    service.wait_idle();
    assert!(rx.try_recv().is_err());
}

/// The file is replaced while it is summarized: what was read is not kept as the summary of
/// the file that was there first, which may come back.
#[test]
fn a_file_replaced_while_it_is_read_leaves_nothing_in_the_cache() {
    let dir = TempDir::new("replaced");
    let cache = TempDir::new("replaced-cache");
    let fake = FakeProvider::new("1");
    let path = dir.join("a.mov");
    fake.add(&path, Synth::tones(2));
    let opened = fake.on_open();
    fake.gate.close();
    let (service, rx) = WaveformService::new(fake.registry(), Some(cache.path()), &plugged_in());
    let ticket = service.request(spec(&path), WaveformPriority::Visible);
    opened.recv_timeout(Duration::from_secs(10)).unwrap();
    std::fs::write(&path, b"fake audio of another file").unwrap();
    fake.gate.open();
    assert!(!ready(&rx, ticket.id()).1);
    assert_eq!(cache_files(&cache), 0);
}

#[test]
fn progress_comes_before_the_result() {
    let dir = TempDir::new("progress");
    let fake = FakeProvider::new("1");
    let path = dir.join("a.mov");
    let synth = Synth {
        block: 4800,
        ..Synth::tones(3)
    };
    fake.add(&path, synth);
    let options = WaveformOptions {
        progress_interval: Duration::ZERO,
        ..WaveformOptions::default()
    };
    let (service, rx) = WaveformService::with_options(fake.registry(), options, &plugged_in());
    let ticket = service.request(WaveformSpec::new(&path, 0), WaveformPriority::Visible);
    let mut seen = Vec::new();
    loop {
        let event = next_event(&rx);
        assert_eq!(event.ticket(), ticket.id());
        match event {
            WaveformEvent::Progress {
                summarized,
                duration,
                ..
            } => {
                assert_eq!(duration, Some(Time::from_secs_int(3)));
                seen.push((summarized, event.fraction().unwrap()));
            }
            WaveformEvent::Ready { .. } => break,
            WaveformEvent::Failed { error, .. } => panic!("{error}"),
        }
    }
    assert_eq!(seen.len(), 30);
    assert!(seen.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(seen.last().unwrap().0, Time::from_secs_int(3));
    assert_eq!(seen.last().unwrap().1, 1.0);
}

#[test]
fn missing_files_and_non_audio_streams_fail_clearly() {
    let dir = TempDir::new("fail");
    let fake = FakeProvider::new("1");
    let path = dir.join("a.mov");
    fake.add(&path, Synth::tones(1));
    let (service, rx) = WaveformService::new(fake.registry(), None, &plugged_in());

    let missing = service.request(spec(&dir.join("gone.mov")), WaveformPriority::Visible);
    match next_result(&rx) {
        WaveformEvent::Failed { ticket, error } => {
            assert_eq!(ticket, missing.id());
            assert!(error.contains("not found"), "{error}");
        }
        other => panic!("{other:?}"),
    }
    let data = service.request(WaveformSpec::new(&path, 1), WaveformPriority::Visible);
    match next_result(&rx) {
        WaveformEvent::Failed { ticket, error } => {
            assert_eq!(ticket, data.id());
            assert!(error.contains("not audio"), "{error}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn background_work_can_be_withdrawn_and_dropping_the_service_stops_everything() {
    let dir = TempDir::new("withdraw");
    let fake = FakeProvider::new("1");
    let (a, b) = (dir.join("a.mov"), dir.join("b.mov"));
    fake.add(&a, Synth::tones(1));
    fake.add(&b, Synth::tones(1));
    let (service, rx) = WaveformService::new(fake.registry(), None, &on_battery());
    let _ta = service.request(spec(&a), WaveformPriority::Background);
    let _tb = service.request(spec(&b), WaveformPriority::Background);
    assert_eq!(service.queued(), 2);
    service.cancel_background();
    assert_eq!(service.queued(), 0);
    service.set_power_profile(&plugged_in());
    service.wait_idle();
    assert!(rx.try_recv().is_err());

    // Dropping the service withdraws waiting jobs; no thread is left behind.
    let (service, rx) = WaveformService::new(fake.registry(), None, &on_battery());
    let _t = service.request(spec(&a), WaveformPriority::Background);
    drop(service);
    assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
    assert_eq!(fake.opens(&a), 0);
}
