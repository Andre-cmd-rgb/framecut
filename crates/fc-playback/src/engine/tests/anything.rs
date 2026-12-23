//! Everything at once: whatever the user, the viewer and the power state do in whatever order,
//! every picture drawn is right, and the engine ends up where it was told to.

use super::drags::is_near;
use super::plans::{Tl, everything, exposed, last_drawn, unsized_titles};
use super::*;

/// The same numbers for the same seed.
pub(super) struct Random(pub u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `everything` as it is, with its first clip deleted, and with all but one clip gone.
pub(super) fn versions() -> Vec<Tl> {
    let mut shorter = everything();
    let first = shorter.first_clip();
    shorter.edit(Edit::RippleDelete {
        clip: first,
        with_linked: false,
    });
    let mut one = Tl::new(1);
    one.place(0, "b.mov", 200, 0, 60);
    vec![everything(), shorter, one]
}

/// Layers without their exposures, which grades change while a frame is on its way.
pub(super) fn ungraded(layers: &[Drawn]) -> Vec<Drawn> {
    let mut layers = unsized_titles(layers);
    for (fill, _) in layers.iter_mut().flat_map(|l| &mut l.sides) {
        if let Fill::File(_, _, exposure, _) = fill {
            *exposure = 0.0;
        }
    }
    layers
}

pub(super) fn constrained() -> PowerProfile {
    fc_power::decide(
        &PowerObservation::DESKTOP,
        UserOverride::AlwaysBattery,
        MachineInfo {
            physical_cores: 2,
            logical_cpus: 2,
        },
    )
}

#[test]
fn anything_in_any_order_ends_where_it_was_told_to() {
    in_any_order(|| {
        let r = rig_with(Duration::from_micros(200), EngineConfig::default());
        r.counts.gop.store(12, Ordering::SeqCst);
        (r, None)
    });
}

/// The same with files that decode slower than they are dragged through: some of the pictures
/// drawn on the way are keyframes.
#[test]
fn anything_in_any_order_ends_exactly_with_slow_files_too() {
    let stood_in = in_any_order(|| {
        let timer = Timer::by_hand();
        let config = EngineConfig::default();
        let took = Duration::from_micros(100);
        let r = rig_by(timer.clone(), None, Screen::default(), took, config);
        r.counts.gop.store(120, Ordering::SeqCst);
        r.counts.keyframes.store(true, Ordering::SeqCst);
        *r.counts.takes.lock().unwrap() = Some((timer.clone(), Duration::from_millis(5)));
        (r, Some(timer))
    });
    assert!(stood_in > 20, "{stood_in}");
}

/// Does all kinds of things to the rigs `rig` makes, whose files are slow if time passes by
/// hand there. Returns how many pictures drawn were only near the right ones.
fn in_any_order(rig: impl Fn() -> (Rig, Option<Timer>)) -> usize {
    let versions = versions();
    let mut stood_in = 0;
    for seed in 1..=12u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let (r, timer) = rig();
        let pass = |ms: u64| {
            if let Some(timer) = &timer {
                timer.advance(Duration::from_millis(ms));
                r.engine.shared.wake_all();
            }
        };
        let mut now = &versions[0];
        now.set(&r);
        for round in 0..6 {
            let mut done = Vec::new();
            for _ in 0..25 {
                let what = random.below(17);
                let at = RATE.time_of_frame(random.below(115) as i64);
                done.push((what, at));
                match what {
                    0..=2 => r.engine.seek(at),
                    3 | 4 => r.engine.scrub(at, SeekIntent::Dragging),
                    5 => r.engine.scrub(at, SeekIntent::Settle),
                    6 | 7 => r.engine.play(),
                    8 => r.engine.pause(),
                    9 | 10 => {
                        now = &versions[random.below(3) as usize];
                        now.set(&r);
                    }
                    11 => r.screen.resize(600 + random.below(9) as u32, 360),
                    12 => {
                        r.screen.broken.store(true, Ordering::SeqCst);
                        r.screen.notify();
                    }
                    13 => r.screen.replace_device(),
                    14 => {
                        let small = random.below(2) == 0;
                        r.engine
                            .set_profile(if small { constrained() } else { profile() });
                    }
                    15 => r.engine.step(random.below(5) as i64 - 2),
                    _ => {
                        r.engine.set_video_visible(random.below(3) > 0);
                        let clip = now.first_clip();
                        r.engine.preview_grades(&[(clip, exposed(1.0))]);
                        r.engine.end_grade_preview();
                    }
                }
                pass(random.below(40));
                if random.below(3) == 0 {
                    std::thread::sleep(Duration::from_micros(random.below(8000)));
                }
            }
            // The dust settles.
            r.screen.replace_device();
            r.engine.set_video_visible(true);
            r.engine.pause();
            let end = r.engine.shared.lock().end;
            let at = random.below(end as u64) as i64;
            // A jump there, or a drag that ends or only rests there.
            let how = random.below(3);
            if how > 0 {
                for n in (0..8).rev() {
                    pass(16);
                    std::thread::sleep(Duration::from_micros(random.below(3000)));
                    let on_the_way = RATE.time_of_frame((at + 25 * n) % end);
                    r.engine.scrub(on_the_way, SeekIntent::Dragging);
                }
            }
            match how {
                0 => r.engine.seek(RATE.time_of_frame(at)),
                1 => r.engine.scrub(RATE.time_of_frame(at), SeekIntent::Settle),
                _ => pass(60),
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            let there = || {
                let drawn = r.screen.drawn.lock().unwrap();
                drawn
                    .last()
                    .is_some_and(|(_, l)| unsized_titles(l) == now.expected(at))
            };
            while !there() {
                assert!(
                    Instant::now() < deadline,
                    "seed {seed} round {round}: frame {at} should show {:#?}, not {:#?}, after {done:?}",
                    now.expected(at),
                    last_drawn(&r)
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert_eq!(r.engine.position(), RATE.time_of_frame(at));
            assert_eq!(r.engine.device_loss(), None);
            let answered = |i: Interaction| i.fate == Fate::Shown;
            wait_until("an answer to the last request", || {
                r.engine.last_interaction().is_some_and(answered)
            });
            assert_eq!(r.engine.shared.lock().request, None);
        }
        for (n, layers) in r.screen.plans.lock().unwrap().iter() {
            let drawn = ungraded(layers);
            let right = |v: &Tl| ungraded(&v.expected(*n)) == drawn;
            if versions.iter().any(right) {
                continue;
            }
            stood_in += 1;
            assert!(
                timer.is_some()
                    && (versions.iter()).any(|v| is_near(&drawn, &ungraded(&v.expected(*n)))),
                "seed {seed}: frame {n} was drawn as {drawn:#?}"
            );
        }
        let counts = Arc::clone(&r.counts);
        drop(r);
        assert_eq!(counts.sessions.load(Ordering::SeqCst), 0);
        assert_eq!(counts.live.load(Ordering::SeqCst), 0);
    }
    stood_in
}

/// Two thousand cuts between thirty files: a few decoders, switched from file to file, and an
/// edit while playing drops nothing.
#[test]
fn a_long_timeline_takes_no_more_decoders_than_a_short_one() {
    const NAMES: [&str; 8] = [
        "a.mov", "b.mov", "c.mov", "d.mov", "e.mov", "f.mov", "g.mov", "h.mov",
    ];
    let clips = |n: usize| -> Vec<(&str, i64)> { (0..n).map(|i| (NAMES[i % 8], 30)).collect() };
    let r = super::paced::paced(Screen::default());
    let (seq, resolver) = timeline(&clips(2000));
    r.engine.set_timeline(seq, resolver.clone());
    shown_first(&r);
    r.engine.play();
    r.step(1..=100);
    let (edited, _) = timeline(&clips(1999));
    let asked = Instant::now();
    r.engine.set_timeline(edited, resolver);
    wait_until("the edit taken over", || {
        let st = r.engine.shared.lock();
        st.stage
            .as_ref()
            .is_some_and(|s| s.timeline == st.timeline_gen)
    });
    println!("taken over in {:?}", asked.elapsed());
    r.step(101..=400);
    let shown = r.screen.shown();
    for (n, picture) in shown.iter().enumerate() {
        let file = (n / 30 % 8) as u32 + 1;
        assert_eq!(*picture, Some((file, (n % 30) as i64)), "frame {n}");
    }
    let s = r.engine.trace_summary();
    assert_eq!((s.dropped, s.underflows, s.late_frames), (0, 0, 0), "{s:?}");
    let sessions = r.counts.sessions.load(Ordering::SeqCst);
    let limit = fc_power::composition_limits(&profile(), fc_power::Pressure::None).max_sessions;
    assert!(sessions <= usize::from(limit), "{sessions} of {limit}");
    let opens = r.counts.opens.load(Ordering::SeqCst);
    assert!(opens <= usize::from(limit), "{opens} opened");
}
