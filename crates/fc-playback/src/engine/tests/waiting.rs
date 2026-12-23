//! What the decode thread needs next doesn't wait for the opener's other, slow work, and what
//! it waits for never holds up what the user asks for meanwhile.

use super::paced::{Paced, paced};
use super::plans::{everything, exposed, has_lut, last_drawn, lut_file};
use super::*;

/// `a.mov`, then `b.mov` at 30 and `c.mov` at 60, whose file the opener will look for and not
/// find, for as long as the resolver's gate holds: its number is 2.
fn stuck_on_the_third(r: &Rig) -> Arc<Probing> {
    let (seq, names) = timeline_in(&[("a.mov", 30), ("b.mov", 30), ("c.mov", 60)], &[]);
    let probing = Arc::new(Probing {
        names,
        delay: Duration::ZERO,
        gate: Gate::default(),
        seen: Mutex::default(),
        on_decode_thread: AtomicUsize::new(0),
    });
    probing.gate.hold_from(2);
    r.engine.set_timeline(seq, probing.clone());
    shown_first(r);
    probing
}

/// Plays until the opener is stuck, with the decoder of `b.mov` waiting behind.
fn get_stuck(r: &Paced, probing: &Probing) {
    r.engine.play();
    // Both files are asked for with the first frame ahead. Time stands still until the opener
    // got to the second of them: on a busy machine it may not run for many frames, and the
    // decode thread would look for `b.mov` itself.
    wait_until("the opener at c.mov", || probing.gate.waiting() == 1);
    r.step(1..=1);
    let opener = &r.engine.shared.opener;
    wait_until("the decoder of b.mov asked for", || opener.waiting() > 0);
}

#[test]
fn a_cut_does_not_wait_for_the_file_after_the_next() {
    let r = paced(Screen::default());
    let probing = stuck_on_the_third(&r);
    get_stuck(&r, &probing);
    let at = r.engine.trace_events().last().unwrap().index;
    // The queue ends before the third file.
    r.step(at + 1..=40);
    let shown = r.screen.shown();
    assert_eq!(
        shown[30..=40],
        (0..=10).map(|n| Some((2, n))).collect::<Vec<_>>()
    );
    assert_eq!(r.counts.opens.load(Ordering::SeqCst), 2, "one per file");
    assert_eq!(probing.gate.waiting(), 1);
    // The file is found in time for its own cut, which is prepared as ever.
    probing.gate.open();
    r.step(41..=70);
    assert_eq!(r.screen.shown().last(), Some(&Some((3, 10))));
    let s = r.engine.trace_summary();
    assert_eq!((s.dropped, s.underflows, s.late_frames), (0, 0, 0), "{s:?}");
}

#[test]
fn a_seek_does_not_wait_for_a_file_it_does_not_show() {
    let r = paced(Screen::default());
    let probing = stuck_on_the_third(&r);
    get_stuck(&r, &probing);
    r.engine.pause();
    r.engine.seek(RATE.time_of_frame(40));
    let i = shown_request(&r.engine, last_id(&r.engine));
    assert_eq!((i.index, i.exact), (40, Some(true)));
    assert_eq!(probing.gate.waiting(), 1);
    probing.gate.open();
}

#[test]
fn a_seek_does_not_wait_for_the_lut_of_the_clip_left_behind() {
    let lut = lut_file("first.cube");
    let graded = GradeParams {
        lut: Some(lut.clone()),
        ..exposed(1.0)
    };
    let r = rig();
    let (seq, names) = timeline_in(
        &[("a.mov", 600), ("b.mov", 600)],
        &[(1, graded.to_operation(1))],
    );
    let loading = r.engine.shared.luts.hold(&lut);
    r.engine.set_timeline(seq, Arc::new(names));
    shown_first(&r);
    r.engine.seek(RATE.time_of_frame(700));
    let first = last_id(&r.engine);
    let opener = &r.engine.shared.opener;
    wait_until("the opener on the LUT", || opener.loads_lut(&lut));
    // Never ungraded first.
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(r.screen.shown().len(), 1);

    r.engine.seek(RATE.time_of_frame(20));
    let i = shown_request(&r.engine, last_id(&r.engine));
    assert_eq!((i.index, i.exact), (20, Some(true)));
    assert_eq!(r.engine.interaction(first).unwrap().fate, Fate::Cancelled);

    r.engine.seek(RATE.time_of_frame(710));
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(r.screen.shown().len(), 2);
    drop(loading);
    shown_request(&r.engine, last_id(&r.engine));
    assert_eq!(has_lut(&last_drawn(&r).1), Some((1.0, true)));
    let _ = std::fs::remove_file(lut);
}

#[test]
fn nothing_runs_while_nothing_changes() {
    let r = rig();
    let sleeps = || r.engine.shared.sleeps.load(Ordering::Relaxed);
    let idle = |when: &str| {
        // What the last change set off ends first.
        let seen = AtomicU64::new(sleeps());
        wait_until("the threads to sleep", || {
            std::thread::sleep(Duration::from_millis(40));
            seen.swap(sleeps(), Ordering::Relaxed) == sleeps()
        });
        let before = (sleeps(), r.screen.shown().len());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!((sleeps(), r.screen.shown().len()), before, "{when}");
    };
    idle("without a timeline");
    everything().set(&r);
    idle("on the first frame");
    r.engine.seek(RATE.time_of_frame(45));
    shown_request(&r.engine, last_id(&r.engine));
    idle("after a seek");
    r.engine.play();
    wait_for_state(&r.engine, PlaybackState::Paused);
    idle("at the end");
    let (long, resolver) = timeline(&[("a.mov", 60_000)]);
    r.engine.set_timeline(long, resolver);
    r.engine.play();
    r.engine.set_video_visible(false);
    idle("hidden, while playing");
    r.engine.clear();
    idle("closed");
}
