//! Playback on time that a test moves by hand, frame by frame: what is shown, dropped or late
//! doesn't depend on how fast the machine is.

use std::sync::mpsc::Receiver;

use fc_audio::PlaybackClock;

use super::*;
use crate::audio::{AudioCmd, AudioFeed};

/// A rig whose time stands still between the steps of its test.
pub(super) struct Paced {
    rig: Rig,
    pub timer: Timer,
}

impl std::ops::Deref for Paced {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

pub(super) fn paced(screen: Screen) -> Paced {
    paced_by(Timer::by_hand(), None, screen)
}

fn paced_by(timer: Timer, clock: Option<EngineClock>, screen: Screen) -> Paced {
    let config = EngineConfig::default();
    Paced {
        rig: rig_by(timer.clone(), clock, screen, Duration::ZERO, config),
        timer,
    }
}

/// The audio thread's side of a clock that sound times, for a test to play.
struct Sound {
    link: Arc<ClockLink>,
    commands: Receiver<AudioCmd>,
    /// Where the device's clock stands.
    device: Arc<Device>,
}

#[derive(Debug, Default)]
struct Device(Mutex<Time>);

impl PlaybackClock for Device {
    fn now(&self) -> Time {
        *self.0.lock().unwrap()
    }
    fn is_running(&self) -> bool {
        true
    }
}

impl Sound {
    /// The sound starts where the engine asked for it last.
    fn start(&self) {
        let last = self.commands.try_iter().filter_map(|c| match c {
            AudioCmd::Play(at, generation) | AudioCmd::Seek(at, generation) => {
                Some((at, generation))
            }
            _ => None,
        });
        let (at, generation) = last.last().expect("the engine asked for sound");
        *self.device.0.lock().unwrap() = at;
        self.link.audio_answer(generation, true);
    }
}

/// [`paced`], with sound.
fn paced_with_sound() -> (Paced, Sound) {
    let timer = Timer::by_hand();
    let link = Arc::new(ClockLink::by(timer.clone()));
    let device = Arc::new(Device::default());
    link.set_audio_clock(device.clone());
    let (tx, commands) = std::sync::mpsc::channel();
    let stats = Default::default();
    let clock = EngineClock::new(Some(AudioFeed { tx, stats }), Arc::clone(&link));
    let sound = Sound {
        link,
        commands,
        device,
    };
    (paced_by(timer, Some(clock), Screen::default()), sound)
}

/// Ten minutes of picture and sound.
fn with_sound() -> (Arc<Sequence>, Arc<dyn SourceResolver>) {
    let mut p = Project::new();
    let seq = p.add_sequence("t", RATE);
    let media = p.add_media("a.mov");
    let mut add = |kind| {
        let edit = Edit::AddTrack { kind, index: None };
        p.apply(seq, edit).unwrap().track.unwrap()
    };
    let tracks = vec![add(TrackKind::Video), add(TrackKind::Audio)];
    let clip = NewClip::new(media, Time::ZERO, RATE.time_of_frame(36_000));
    p.apply(seq, Edit::Append { tracks, clip }).unwrap();
    let seq = Arc::new(p.sequence(seq).unwrap().clone());
    (seq, Arc::new(Names(vec![(media, "a.mov")])))
}

/// Whether video goes on without the sound within some seconds, with nobody but the engine
/// looking at the clock.
fn goes_on(r: &Paced) {
    wait_until("video without the sound", || {
        r.timer.advance(Duration::from_millis(100));
        !r.engine.audio_driven()
    });
}

#[test]
fn sound_that_never_comes_does_not_stop_the_clock_of_hidden_video() {
    let (r, _sound) = paced_with_sound();
    let (seq, resolver) = with_sound();
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.set_video_visible(false);
    r.engine.play();
    assert!(r.engine.audio_driven());
    goes_on(&r);
}

#[test]
fn sound_that_stops_while_a_picture_is_missing_does_not_stop_the_clock() {
    let (r, sound) = paced_with_sound();
    let (seq, resolver) = with_sound();
    r.counts.gate.hold_from(10);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    sound.start();
    wait_until("the read", || r.counts.gate.waiting() == 1);
    // The sound plays a little longer than the picture: both are on a drive that is gone.
    *sound.device.0.lock().unwrap() = RATE.time_of_frame(40);
    wait_until("the missing frame noticed", || {
        r.engine.trace_summary().underflows == 1
    });
    assert!(r.engine.audio_driven());
    goes_on(&r);
    r.counts.gate.open();
}

impl Paced {
    /// Moves time on until `frame` is due.
    pub fn move_to(&self, frame: i64) {
        let shared = &self.engine.shared;
        let left = RATE.time_of_frame(frame) - shared.clock.now();
        let ns = left
            .seconds()
            .checked_mul(Rational::from_int(1_000_000_000))
            .unwrap()
            .ceil();
        self.timer.advance(Duration::from_nanos(ns as u64));
        shared.wake_all();
    }

    /// Waits for playback to have shown `frame` last.
    fn shown(&self, frame: i64) {
        wait_until(&format!("frame {frame}"), || {
            let st = self.engine.shared.lock();
            st.trace.events.last().map(|e| e.index) == Some(frame)
        });
    }

    /// Waits for the queue to be full, or to hold all there is up to the end or the gate, and
    /// for the titles it shows.
    fn filled(&self) {
        wait_until("a full queue", || {
            let st = self.engine.shared.lock();
            st.queue.len() >= st.frames_ahead
                || st.next_decode >= st.end
                || self.counts.gate.waiting() > 0
        });
        self.engine._titles.wait_idle();
    }

    /// Plays each of `frames` when it is due, once all that can be is decoded.
    pub fn step(&self, frames: std::ops::RangeInclusive<i64>) {
        for frame in frames {
            self.filled();
            self.move_to(frame);
            self.shown(frame);
        }
    }

    /// Plays a timeline of `frames` from its first, on screen, to its end.
    pub fn play_through(&self, frames: i64) {
        self.engine.play();
        self.step(1..=frames - 1);
        self.move_to(frames);
        wait_for_state(&self.engine, PlaybackState::Paused);
    }
}

#[test]
fn seeking_while_playing_continues_from_the_target() {
    let r = paced(Screen::default());
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    r.step(1..=4);
    r.engine.seek(RATE.time_of_frame(3000));
    // Due at once: time stands still.
    r.shown(3000);
    r.step(3001..=3005);
    let frames: Vec<i64> = r.screen.shown().iter().map(|s| s.unwrap().1).collect();
    assert_eq!(frames, [0, 1, 2, 3, 4, 3000, 3001, 3002, 3003, 3004, 3005]);
    // A seek is not a hitch: its frame starts a run of its own, the only one besides the
    // first.
    let events = r.engine.trace_events();
    let runs = events.iter().filter(|e| e.starts_run).map(|e| e.index);
    assert_eq!(runs.collect::<Vec<_>>(), [1, 3000]);
    let s = r.engine.trace_summary();
    assert_eq!((s.dropped, s.underflows, s.late_frames), (0, 0, 0), "{s:?}");
}

#[test]
fn resuming_continues_after_the_frame_on_screen() {
    let r = paced(Screen::default());
    let (seq, resolver) = timeline(&[("a.mov", 600)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    r.step(1..=6);
    r.engine.pause();
    assert_eq!(r.engine.position(), RATE.time_of_frame(6));
    r.engine.play();
    r.step(7..=9);
    let frames: Vec<i64> = r.screen.shown().iter().map(|s| s.unwrap().1).collect();
    assert_eq!(frames, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
}

#[test]
fn after_a_stall_the_decoder_skips_frames_it_would_only_drop() {
    let r = paced(Screen::default());
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    // A picture is known to be the one for its frame once the next is read: 39 is stuck too.
    r.counts.gate.hold_from(40);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    // The queue covers the first of the stall.
    r.step(1..=38);
    assert_eq!(r.engine.trace_summary().underflows, 0);
    r.move_to(64);
    wait_until("the missing frame noticed", || {
        r.engine.trace_summary().underflows == 1
    });
    r.counts.gate.open();
    // The frame it was stuck at is shown, late. The next is the one due next.
    r.shown(39);
    r.step(65..=80);
    let s = r.engine.trace_summary();
    assert_eq!((s.skipped, s.dropped, s.underflows), (25, 25, 1), "{s:?}");
    assert_eq!(s.late_frames, 1, "{s:?}");
    let events = r.engine.trace_events();
    let jumps: Vec<_> = events
        .iter()
        .filter(|e| e.dropped_before > 0)
        .map(|e| (e.index, e.dropped_before, e.skipped_before))
        .collect();
    assert_eq!(jumps, [(65, 25, 25)]);
}

#[test]
fn a_stall_is_one_underflow_until_the_decoder_has_caught_up() {
    let r = paced(Screen::default());
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.counts.gate.hold_from(21);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    r.step(1..=19);
    let underflows = || r.engine.trace_summary().underflows;
    r.move_to(22);
    wait_until("the missing frame noticed", || underflows() == 1);
    // Too few frames behind to skip any: 20 and 21 come one by one, both late.
    for frame in [20, 21] {
        r.counts.gate.hold_from(frame + 2);
        r.shown(frame);
        // Time for the present thread to look for the next one, which is due as well.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(underflows(), 1, "after frame {frame}");
    }
    // Another one, once it has caught up.
    r.counts.gate.hold_from(41);
    r.step(22..=39);
    r.move_to(40);
    wait_until("the second stall noticed", || underflows() == 2);
    r.counts.gate.open();
    r.shown(40);
}

#[test]
fn at_risk_steps_quality_down_and_back_without_flapping() {
    let r = paced(Screen {
        scales: true,
        ..Screen::default()
    });
    let changes = healthy_changes(&r);
    let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    r.step(1..=30);
    assert!(changes.lock().unwrap().is_empty());
    // The decoder stops: playback lives off the queue, which runs low.
    r.filled();
    let last = r.engine.shared.lock().next_decode - 1;
    r.counts.gate.hold_from(last + 1);
    r.step(31..=last);
    let health = |at_risk, quality| PlaybackHealth {
        at_risk,
        quality,
        dropping: false,
    };
    let down = [
        health(true, PreviewQuality::Full),
        health(true, PreviewQuality::Reduced),
    ];
    assert_eq!(*changes.lock().unwrap(), down);
    assert_eq!(
        *r.screen.quality.lock().unwrap(),
        [(PreviewQuality::Reduced, false)]
    );
    // It goes on: once the queue has been healthy for a while, back to full quality.
    r.counts.gate.open();
    let healthy = last + 2 * 60;
    r.step(last + 1..=healthy - 1);
    assert_eq!(*changes.lock().unwrap(), down, "not yet");
    r.step(healthy..=healthy + 60);
    let up = [
        health(false, PreviewQuality::Reduced),
        health(false, PreviewQuality::Full),
    ];
    assert_eq!(*changes.lock().unwrap(), [down, up].concat(), "no flapping");
    assert_eq!(
        *r.screen.quality.lock().unwrap(),
        [
            (PreviewQuality::Reduced, false),
            (PreviewQuality::Full, false)
        ]
    );
    let s = r.engine.trace_summary();
    assert_eq!(
        (s.risk_entries, s.dropped, s.underflows),
        (1, 0, 0),
        "{s:?}"
    );
    // Only trouble steps the quality down.
    let events = r.engine.trace_events();
    let first = events.iter().find(|e| e.reduced).expect("a reduced frame");
    assert!(first.at_risk, "{first:?}");
}

#[test]
fn frames_dropped_at_reduced_quality_are_reported() {
    let r = paced(Screen {
        scales: true,
        ..Screen::default()
    });
    let changes = healthy_changes(&r);
    let (seq, resolver) = timeline(&[("a.mov", 100_000)]);
    r.engine.set_timeline(seq, resolver);
    shown_first(&r);
    r.engine.play();
    let mut at = 30;
    r.step(1..=at);
    // Every other frame is passed over, twice at full quality and once more.
    for _ in 0..3 {
        r.filled();
        at += 2;
        r.move_to(at);
        r.shown(at);
    }
    let last = *changes.lock().unwrap().last().unwrap();
    assert_eq!(
        last,
        PlaybackHealth {
            at_risk: true,
            quality: PreviewQuality::Reduced,
            dropping: true
        }
    );
    r.engine.pause();
    wait_until("nothing is wrong while paused", || {
        changes.lock().unwrap().last() == Some(&PlaybackHealth::default())
    });
}

#[test]
fn a_slow_resolver_prepares_the_next_clip_without_stalling_playback() {
    let r = paced(Screen::default());
    let (seq, names) = timeline_in(&[("a.mov", 90), ("b.mov", 90), ("c.mov", 60)], &[]);
    let probing = Arc::new(Probing {
        seen: Mutex::new(HashSet::from([names.0[0].0])),
        names,
        delay: Duration::ZERO,
        gate: Gate::default(),
        on_decode_thread: AtomicUsize::new(0),
    });
    probing.gate.hold_from(1);
    r.engine.set_timeline(seq, probing.clone());
    shown_first(&r);
    r.engine.play();
    let mut frame = 0;
    for (cut, known) in [(90, 2), (180, 3)] {
        // The next clip is being probed long before the queue reaches it...
        wait_until("the next clip looked up", || probing.gate.waiting() == 1);
        // ...and still is when the queue is about to.
        let depth = r.engine.shared.lock().frames_ahead as i64;
        let near = cut - depth - 1;
        assert!(
            near - frame > depth,
            "looked up for longer than the queue lasts"
        );
        r.step(frame + 1..=near);
        assert_eq!(probing.gate.waiting(), 1);
        probing.gate.hold_from(known);
        frame = cut + 1;
        r.step(near + 1..=frame);
    }
    r.step(frame + 1..=239);
    r.move_to(240);
    wait_for_state(&r.engine, PlaybackState::Paused);
    // Playback never waited.
    let s = r.engine.trace_summary();
    assert_eq!(
        (s.dropped, s.skipped, s.underflows, s.late_frames),
        (0, 0, 0, 0),
        "{s:?}"
    );
    assert_eq!(s.max_resolve_ms, 0.0, "{s:?}");
    let shown = r.screen.shown();
    let of = |source: u32, frames: i64| (0..frames).map(move |n| Some((source, n)));
    let all: Vec<_> = of(1, 90).chain(of(2, 90)).chain(of(3, 60)).collect();
    assert_eq!(shown, all);
    // Asked once per cut ahead, not once per frame.
    let opens = r.counts.opens.load(Ordering::SeqCst);
    assert!(opens <= 3, "opens: {opens}");
}
