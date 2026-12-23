//! Files that are read too slowly for their sound.

use std::sync::atomic::AtomicBool;

use super::*;
use crate::clock::Timer;

fn on_a_drive(on_read: impl Fn() + Send + Sync + 'static) -> ProviderRegistry {
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Drive {
        on_read: Some(Arc::new(on_read)),
        ..Drive::default()
    }));
    providers
}

/// What the listener heard since the last call.
fn news(clock: &EngineClock) -> impl FnMut() -> Vec<LateSound> + use<> {
    let (tx, rx) = std::sync::mpsc::channel();
    clock.on_late_sound(move |l| tx.send(l).unwrap());
    move || rx.try_iter().collect()
}

fn gaps() -> LateSound {
    LateSound::Gaps(PathBuf::from("a"))
}

/// The real thread, with a drive that takes longer for the sound than playing it.
#[test]
fn a_drive_too_slow_for_the_sound_is_told_once_and_pause_still_pauses() {
    let device = LiveDevice::new();
    let slow = Arc::new(AtomicBool::new(false));
    let by = slow.clone();
    // 20 ms of sound with every read.
    let providers = on_a_drive(move || {
        let ms = if by.load(Ordering::Relaxed) { 35 } else { 0 };
        std::thread::sleep(Duration::from_millis(ms));
    });
    let (clock, thread) = live(&device, providers);
    let mut news = news(&clock);
    clock.set_timeline(
        &timeline_of(Time::ZERO, Time::from_secs_int(600)),
        &sources(),
    );
    clock.start(Time::ZERO);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(news(), [], "fast enough");
    slow.store(true, Ordering::Relaxed);
    let started = Instant::now();
    let mut heard = Vec::new();
    while heard.is_empty() {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
        heard = news();
    }
    assert_eq!(heard, [gaps()]);
    // The gaps go on, and nobody hears of them again.
    let before = device.st().dry;
    std::thread::sleep(Duration::from_millis(1_500));
    assert!(device.st().dry > before);
    assert_eq!(news(), []);
    // The thread is busy reading all the time, and still does what it is told.
    clock.stop();
    let stopped = Instant::now();
    while device.st().since.is_some() {
        assert!(stopped.elapsed() < Duration::from_secs(5), "still playing");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Starting again doesn't end the episode, closing the project does.
    clock.start(ms(500));
    clock.clear_timeline();
    clock.shutdown();
    thread.join().unwrap();
    assert_eq!(news(), [LateSound::Over]);
}

/// Once per read, video notices that the sound stands still and goes on without it.
#[test]
fn sound_that_is_given_up_names_the_file_it_waited_for() {
    let timer = Timer::by_hand();
    let link = Arc::new(ClockLink::by(timer.clone()));
    let slow = Arc::new(AtomicBool::new(false));
    let (by, video) = (slow.clone(), link.clone());
    let providers = on_a_drive(move || {
        if by.load(Ordering::Relaxed) {
            video.now();
            timer.advance(Duration::from_secs(6));
            video.now();
            std::thread::sleep(WAKE);
        }
    });
    let device = Device::new();
    let (mut feeder, clock, _, rx) = rig_with(Some(device.clone()), providers, link);
    let seq = timeline_of(Time::ZERO, Time::from_secs_int(600));
    clock.set_timeline(&seq, &sources());
    let (mut heard, mut news) = (heard(&clock), news(&clock));
    clock.start(Time::ZERO);
    deliver(&mut feeder, &rx);
    assert!(clock.audio_driven());
    slow.store(true, Ordering::Relaxed);
    let mut ticks = 0;
    while feeder.mode != Mode::Stopped {
        device.drain();
        device.st().clock += ms(10);
        feeder.tick(true);
        ticks += 1;
        assert!(ticks < 50, "never given up");
    }
    assert!(!clock.audio_driven() && clock.is_running());
    assert_eq!(news(), [LateSound::GivenUp(PathBuf::from("a"))]);
    let outputs = heard();
    assert!(
        outputs.iter().all(|o| *o == SoundOutput::Works),
        "{outputs:?}"
    );
    // The next start tries again.
    slow.store(false, Ordering::Relaxed);
    clock.stop();
    clock.start(ms(500));
    deliver(&mut feeder, &rx);
    assert!(clock.audio_driven());
    assert_eq!(news(), [gaps()]);
}

/// Playing without sound is over once an edit brings the sound back, too.
#[test]
fn sound_that_joins_after_it_was_given_up_is_told() {
    let device = Device::new();
    let (mut feeder, clock, _, rx) = rig(Some(device.clone()));
    let mut news = news(&clock);
    clock.set_timeline(&silent_timeline(), &sources());
    clock.start(Time::ZERO);
    let given_up = feeder.lateness.gave_up("a".into());
    feeder.late(given_up);
    assert_eq!(news(), [LateSound::GivenUp("a".into())]);
    let seq = timeline_of(Time::ZERO, Time::from_secs_int(600));
    clock.set_timeline(&seq, &sources());
    deliver(&mut feeder, &rx);
    device.st().clock = clock.now() + ms(10);
    feeder.tick(true);
    assert!(clock.audio_driven());
    assert_eq!(news(), [gaps()]);
}

#[test]
fn an_output_that_keeps_stopping_is_not_blamed_on_a_file() {
    let timer = Timer::by_hand();
    let link = Arc::new(ClockLink::by(timer.clone()));
    let device = Device::new();
    let (mut feeder, clock, _, rx) =
        rig_with(Some(device.clone()), on_a_drive(|| ()), link.clone());
    let seq = timeline_of(Time::ZERO, Time::from_secs_int(600));
    clock.set_timeline(&seq, &sources());
    let (mut heard, mut news) = (heard(&clock), news(&clock));
    // One was slow when this was played before.
    feeder.slow = Some("a".into());
    clock.start(Time::ZERO);
    deliver(&mut feeder, &rx);
    let mut ticks = 0;
    while feeder.mode != Mode::Stopped {
        link.now();
        timer.advance(Duration::from_secs(6));
        link.now();
        for _ in 0..2 {
            device.st().clock += ms(10);
            feeder.tick(true);
        }
        ticks += 1;
        assert!(ticks < 50, "never given up");
    }
    assert!(!clock.audio_driven() && clock.is_running());
    assert_eq!(news(), []);
    assert!(matches!(heard().last(), Some(SoundOutput::Missing(_))));
}
