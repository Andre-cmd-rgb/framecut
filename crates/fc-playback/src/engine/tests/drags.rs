//! Dragging the playhead faster than files decode: keyframes on the way, the exact frame
//! whenever the drag rests or ends. Decoding takes time that only the test's timer knows.

use std::cell::Cell;

use super::paced::{Paced, paced};
use super::plans::{Tl, everything, exposed, last_drawn, unsized_titles};
use super::*;

/// Frames from one keyframe to the next: two seconds.
const GOP: i64 = 120;
/// Decoding a frame takes this long: 1.7 times as fast as it plays.
const TAKES: Duration = Duration::from_millis(10);
/// The pointer moves this often.
const TICK: Duration = Duration::from_millis(16);
/// Longer than a drag may rest before the exact frame is wanted.
const REST: Duration = Duration::from_millis(60);

/// A paused rig with long groups of pictures. How fast they decode was measured with a seek to
/// each of `measured`, one in each file: every file here is another kind of stream.
fn slow_files(tl: &Tl, measured: &[i64]) -> Paced {
    let r = paced(Screen::default());
    r.counts.gop.store(GOP, Ordering::SeqCst);
    r.counts.keyframes.store(true, Ordering::SeqCst);
    *r.counts.takes.lock().unwrap() = Some((r.timer.clone(), TAKES));
    tl.set(&r);
    shown_first(&r);
    for &frame in measured {
        seek(&r, frame);
    }
    r
}

/// A minute of `a.mov`.
fn one_file() -> Tl {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 3600);
    tl
}

/// Keeps decoded pictures to show again.
fn keeping() -> PowerProfile {
    PowerProfile {
        frame_cache_bytes: 512 << 20,
        ..profile()
    }
}

fn seek(r: &Paced, frame: i64) {
    r.engine.seek(RATE.time_of_frame(frame));
    exact(r, last_id(&r.engine), frame);
}

fn decoded(r: &Rig) -> usize {
    r.counts.decoded.load(Ordering::SeqCst)
}

/// The keyframes decoded alone so far, by source and frame.
fn keys(r: &Rig) -> Vec<(u32, i64)> {
    r.counts.keys.lock().unwrap().clone()
}

/// The next move of a drag, to `frame`.
fn drag(r: &Paced, frame: i64) -> u64 {
    r.timer.advance(TICK);
    r.engine
        .scrub(RATE.time_of_frame(frame), SeekIntent::Dragging);
    last_id(&r.engine)
}

/// Two moves to `frame` from elsewhere, the second fast.
fn dash(r: &Paced, frame: i64) -> Interaction {
    dash_from(r, frame - 30, frame)
}

fn dash_from(r: &Paced, start: i64, frame: i64) -> Interaction {
    drag(r, start);
    put_off(r);
    let id = drag(r, frame);
    near(r, id)
}

fn release(r: &Rig, frame: i64) -> u64 {
    r.engine
        .scrub(RATE.time_of_frame(frame), SeekIntent::Settle);
    last_id(&r.engine)
}

/// Waits until it is clear that the last move is answered later.
fn put_off(r: &Rig) {
    wait_until("the move put off", || {
        let st = r.engine.shared.lock();
        st.waits == Some(st.run)
    });
}

/// The pointer rests.
fn rest(r: &Paced) {
    r.timer.advance(REST);
    r.engine.shared.wake_all();
}

/// Waits for request `id` to be answered with a picture near it.
fn near(r: &Rig, id: u64) -> Interaction {
    wait_until("a picture near it", || {
        let i = r.engine.interaction(id);
        i.is_some_and(|i| i.near_shown_ms.is_some())
    });
    r.engine.interaction(id).unwrap()
}

/// Waits for request `id` to be answered with `frame` itself.
fn exact(r: &Rig, id: u64, frame: i64) -> Interaction {
    let i = shown_request(&r.engine, id);
    assert_eq!((i.index, i.fate), (frame, Fate::Shown), "{i:?}");
    assert_ne!(i.exact, Some(false), "{i:?}");
    i
}

fn ms(frame: i64) -> f64 {
    RATE.time_of_frame(frame).as_secs_f64() * 1000.0
}

/// Nothing decodes, shows or wakes up any more.
fn assert_idle(r: &Rig) {
    let sleeps = || r.engine.shared.sleeps.load(Ordering::Relaxed);
    let seen = AtomicU64::new(sleeps());
    wait_until("the threads to sleep", || {
        std::thread::sleep(Duration::from_millis(20));
        seen.swap(sleeps(), Ordering::Relaxed) == sleeps()
    });
    let now = || (sleeps(), decoded(r), r.screen.shown().len());
    let before = now();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(now(), before);
}

#[test]
fn a_fast_drag_shows_keyframes_and_rests_on_the_exact_frame() {
    let r = slow_files(&one_file(), &[20]);
    let reported = positions(&r.engine);
    let (shown, before) = (r.screen.shown().len(), decoded(&r));
    drag(&r, 1000);
    put_off(&r);
    let mut last = 0;
    for frame in [1030, 1060, 1090, 1120, 1150, 1180] {
        let i = near(&r, drag(&r, frame));
        let key = if frame < 1140 { 1080 } else { 1200 };
        assert_eq!(
            (i.near_pts_ms, i.target_ms),
            (Some(ms(key)), Some(ms(frame)))
        );
        assert_eq!((i.shown_ms, i.exact), (None, None), "{i:?}");
        last = i.id;
    }
    assert_eq!(r.engine.position(), RATE.time_of_frame(1180));
    // One picture decoded for each keyframe, each drawn once, and never reported as the frame
    // at the playhead.
    let two = [Some((1, 1080)), Some((1, 1200))];
    assert_eq!(r.screen.shown()[shown..], two);
    assert_eq!(decoded(&r) - before, 2);
    assert_eq!(*reported.lock().unwrap(), []);
    let earlier = r.engine.interaction(last - 1).unwrap();
    assert_eq!(earlier.settled_fate(true), Fate::Preview);

    rest(&r);
    let i = exact(&r, last, 1180);
    assert_eq!((i.exact, i.pts_ms), (Some(true), Some(ms(1180))));
    assert_eq!(r.screen.shown()[shown + 2..], [Some((1, 1180))]);
    wait_until("the report", || !reported.lock().unwrap().is_empty());
    assert_eq!(*reported.lock().unwrap(), [RATE.time_of_frame(1180)]);
    // Letting go there changes nothing.
    let before = decoded(&r);
    exact(&r, release(&r, 1180), 1180);
    assert_idle(&r);
    assert_eq!(decoded(&r), before);
    assert_eq!(r.screen.shown().len(), shown + 3);
}

/// The history of decoded pictures knows what shows next; keyframes decoded alone don't.
#[test]
fn keyframes_shown_on_the_way_are_not_kept_as_exact_ones() {
    let r = slow_files(&one_file(), &[20]);
    r.engine.set_profile(keeping());
    let i = dash(&r, 1075);
    assert_eq!(i.near_pts_ms, Some(ms(1080)));
    let before = decoded(&r);
    let i = exact(&r, release(&r, 1080), 1080);
    assert_eq!(i.next_pts_ms, Some(ms(1081)));
    assert!(decoded(&r) > before);
}

/// A drag that comes to the keyframe on screen isn't thrown back to pictures decoded before that
/// lie between the two. Anywhere else those are shown.
#[test]
fn kept_pictures_do_not_make_a_steady_drag_step_back() {
    let r = slow_files(&one_file(), &[20]);
    r.engine.set_profile(keeping());
    seek(&r, 965);
    seek(&r, 990);
    seek(&r, 3000);
    let i = dash_from(&r, 1100, 1010);
    assert_eq!(i.near_pts_ms, Some(ms(960)));
    let (shown, before) = (r.screen.shown().len(), decoded(&r));
    let id = drag(&r, 985);
    assert_eq!(near(&r, id).near_pts_ms, Some(ms(960)));
    assert_eq!(r.screen.shown().len(), shown);
    rest(&r);
    exact(&r, id, 985);
    // Turning around, it moves away from the keyframe.
    exact(&r, drag(&r, 988), 988);
    assert_eq!(decoded(&r), before);
}

/// The same when the keyframe still waits for the screen, which is busy with the one before.
#[test]
fn a_steady_drag_does_not_step_back_from_what_is_shown_next() {
    let r = slow_files(&one_file(), &[20]);
    r.engine.set_profile(keeping());
    seek(&r, 965);
    seek(&r, 990);
    seek(&r, 3000);
    let shown = r.screen.shown().len();
    r.screen.gate.hold_from(0);
    drag(&r, 1200);
    put_off(&r);
    drag(&r, 1130);
    wait_until("the draw", || r.screen.gate.waiting() == 1);
    let id = drag(&r, 1010);
    wait_until("the next keyframe", || waiting(&r, id));
    let id = drag(&r, 985);
    wait_until("its answer", || waiting(&r, id));
    r.screen.gate.open();
    assert_eq!(near(&r, id).near_pts_ms, Some(ms(960)));
    assert_eq!(r.screen.shown()[shown..], [Some((1, 1080)), Some((1, 960))]);
    exact(&r, release(&r, 985), 985);
}

#[test]
fn a_release_ends_with_the_exact_frame_whatever_is_going_on() {
    let r = slow_files(&one_file(), &[20]);
    // Over a keyframe on screen, at the same frame and at another.
    let i = dash(&r, 1130);
    release(&r, 1130);
    exact(&r, i.id, 1130);
    dash(&r, 2050);
    exact(&r, release(&r, 2033), 2033);
    // While a keyframe is decoded: it isn't shown any more.
    for (at, end) in [(730, 730), (3010, 3001)] {
        let shown = r.screen.shown().len();
        r.counts.gate.hold_from(0);
        drag(&r, at - 30);
        put_off(&r);
        drag(&r, at);
        wait_until("the keyframe", || r.counts.gate.waiting() == 1);
        let id = release(&r, end);
        r.counts.gate.open();
        exact(&r, id, end);
        assert_eq!(r.screen.shown()[shown..], [Some((1, end))]);
    }
    // While one is drawn.
    let shown = r.screen.shown().len();
    r.screen.gate.hold_from(0);
    drag(&r, 1500);
    put_off(&r);
    drag(&r, 1530);
    wait_until("the draw", || r.screen.gate.waiting() == 1);
    let id = release(&r, 1530);
    r.screen.gate.open();
    exact(&r, id, 1530);
    assert_eq!(
        r.screen.shown()[shown..],
        [Some((1, 1560)), Some((1, 1530))]
    );
    // And before it is even clear how fast it is.
    drag(&r, 400);
    exact(&r, release(&r, 400), 400);
    assert_idle(&r);
}

#[test]
fn turning_around_again_and_again_ends_with_the_exact_frame() {
    let r = slow_files(&one_file(), &[20]);
    drag(&r, 1000);
    let mut id = 0;
    for turn in 0..6 {
        for n in 1..=8 {
            let way = if turn % 2 == 0 { n } else { 8 - n };
            id = drag(&r, 1000 + 30 * way);
        }
    }
    let i = near(&r, id);
    assert_eq!((i.index, i.near_pts_ms), (1000, Some(ms(960))));
    exact(&r, release(&r, 1000), 1000);
    assert_idle(&r);
}

/// The first move says nothing about the speed; nothing is decoded for it before the next one,
/// or before there is none.
#[test]
fn one_move_shows_the_exact_frame_after_a_moment() {
    let r = slow_files(&one_file(), &[20]);
    let before = decoded(&r);
    let id = drag(&r, 1500);
    put_off(&r);
    assert_eq!(decoded(&r), before);
    assert_eq!(r.engine.interaction(id).unwrap().start_ms, None);
    rest(&r);
    exact(&r, id, 1500);
    assert_eq!(keys(&r), []);
}

#[test]
fn drags_that_files_keep_up_with_show_exact_frames_only() {
    // Slow: as fast as it plays.
    let r = slow_files(&one_file(), &[20]);
    drag(&r, 1000);
    for n in 1..30 {
        exact(&r, drag(&r, 1000 + n), 1000 + n);
    }
    assert_eq!(keys(&r), []);
    // Every frame a keyframe, however fast.
    let mut tl = Tl::new(1);
    tl.place(0, "a.intra", 0, 0, 3600);
    let r = slow_files(&tl, &[20]);
    for n in 1..30 {
        exact(&r, drag(&r, 100 * n), 100 * n);
    }
    // A proxy, though it is as slow as the first one here.
    let mut tl = Tl::new(1);
    tl.place(0, "a.proxy", 0, 0, 3600);
    let r = slow_files(&tl, &[20]);
    for n in 1..10 {
        exact(&r, drag(&r, 300 * n), 300 * n);
    }
    assert_eq!(keys(&r), []);
    // Files that don't know their keyframes: as before there were any.
    r.counts.keyframes.store(false, Ordering::SeqCst);
    one_file().set(&r);
    seek(&r, 100);
    for n in 1..10 {
        exact(&r, drag(&r, 300 * n), 300 * n);
    }
    // And one that nobody knows yet how fast it decodes: this tells.
    let r = slow_files(&one_file(), &[]);
    exact(&r, drag(&r, 1010), 1010);
    assert_eq!(keys(&r), []);
    dash(&r, 2000);
}

/// The frames after the one on screen take less decoding than others: a drag forward reads on as
/// long as that keeps up with it.
#[test]
fn a_drag_forward_reads_on_while_it_keeps_up() {
    // Four times as fast as it plays, and more than twice as fast as it decodes.
    let r = slow_files(&one_file(), &[20]);
    seek(&r, 1000);
    for n in 1..8 {
        exact(&r, drag(&r, 1000 + 4 * n), 1000 + 4 * n);
    }
    assert_eq!(keys(&r), []);
    // Forty at a time takes longer than the playhead stays anywhere near.
    seek(&r, 2000);
    rest(&r);
    drag(&r, 2040);
    put_off(&r);
    let i = near(&r, drag(&r, 2080));
    assert_eq!(i.near_pts_ms, Some(ms(2040)));
    rest(&r);
}

/// Exact pictures were fast enough until the drag got faster: the one being decoded would come
/// from far behind.
#[test]
fn a_drag_that_gets_faster_leaves_the_exact_picture_behind() {
    let r = slow_files(&one_file(), &[20]);
    r.counts.gate.hold_from(1000);
    drag(&r, 1010);
    put_off(&r);
    let slow = drag(&r, 1011);
    wait_until("its decoding", || r.counts.gate.waiting() == 1);
    drag(&r, 1070);
    let id = drag(&r, 1100);
    r.counts.gate.open();
    let i = near(&r, id);
    assert_eq!(i.near_pts_ms, Some(ms(1080)));
    assert_eq!(r.engine.interaction(slow).unwrap().fate, Fate::Cancelled);
    assert!(!r.screen.shown().contains(&Some((1, 1011))));
}

#[test]
fn a_keyframe_that_does_not_decode_makes_the_drag_exact() {
    let r = slow_files(&one_file(), &[20]);
    r.counts.damaged_key.store(1080, Ordering::SeqCst);
    drag(&r, 1040);
    put_off(&r);
    let id = drag(&r, 1070);
    let i = exact(&r, id, 1070);
    // That answers it, and nothing else later.
    assert!(i.decoded_ms.is_some(), "{i:?}");
    assert_eq!(r.engine.shared.lock().request, None);
    // It isn't tried again.
    for frame in [1370, 1670, 1970] {
        exact(&r, drag(&r, frame), frame);
    }
    assert_eq!(keys(&r), [(1, 1080)]);
}

#[test]
fn playing_after_a_drag_starts_with_the_frame_at_the_playhead() {
    let r = slow_files(&one_file(), &[20]);
    dash(&r, 1105);
    let shown = r.screen.shown().len();
    *r.counts.takes.lock().unwrap() = None;
    r.engine.play();
    r.step(1105..=1130);
    let played: Vec<_> = (1105..=1130).map(|n| Some((1, n))).collect();
    assert_eq!(r.screen.shown()[shown..], played);
    // The same after a move that nothing was shown for.
    r.engine.pause();
    drag(&r, 2000);
    let shown = r.screen.shown().len();
    r.engine.play();
    r.step(2000..=2010);
    let played: Vec<_> = (2000..=2010).map(|n| Some((1, n))).collect();
    assert_eq!(r.screen.shown()[shown..], played);
}

/// Until a file was read, its keyframes are only known by when they are decoded, some frames
/// before they show: one listed just before the out point may be the next shot's first picture.
#[test]
fn a_keyframe_listed_before_the_out_point_and_shown_after_it_is_left_out() {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 600);
    tl.place(0, "b.mov", 300, 600, 60);
    tl.place(0, "c.mov", 300, 660, 60);
    let r = slow_files(&tl, &[20]);
    r.counts.listed_early.store(2, Ordering::SeqCst);
    // Frames 355 and 359, with the keyframe at 360 listed at 358: after and before them.
    for (frame, source) in [(655, 2), (719, 3)] {
        let shown = r.screen.shown().len();
        assert_eq!(dash(&r, frame).near_pts_ms, Some(ms(240)));
        assert_eq!(r.screen.shown()[shown..], [Some((source, 240))]);
        exact(&r, release(&r, frame), frame);
    }
}

/// Three shots: `a.mov` up to the middle of a group, `b.mov` from just after a keyframe and a
/// piece of a group of `c.mov`.
fn shots() -> Tl {
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 240, 0, 230);
    tl.place(0, "b.mov", 370, 230, 300);
    tl.place(0, "c.mov", 610, 530, 50);
    tl
}

#[test]
fn drags_show_the_shot_under_the_playhead() {
    let r = slow_files(&shots(), &[20, 250, 570]);
    // Frame 340 of a.mov: the keyframe after it.
    assert_eq!(dash(&r, 100).near_pts_ms, Some(ms(360)));
    // Frames 445 and 469: the one after them, 480, comes after the cut, where the camera may
    // have been somewhere else already.
    assert_eq!(near(&r, drag(&r, 205)).near_pts_ms, Some(ms(360)));
    assert_eq!(near(&r, drag(&r, 229)).near_pts_ms, Some(ms(360)));
    // Frame 380 of b.mov: the keyframe before its in point leads up to it.
    let i = near(&r, drag(&r, 240));
    assert_eq!((&*i.source, i.near_pts_ms), ("b.mov", Some(ms(360))));
    // c.mov has no keyframe between its ends.
    let i = near(&r, drag(&r, 570));
    assert_eq!((&*i.source, i.near_pts_ms), ("c.mov", Some(ms(600))));
    exact(&r, release(&r, 575), 575);
}

#[test]
fn a_keyframe_of_a_shot_left_behind_is_not_shown() {
    let r = slow_files(&shots(), &[20, 250, 570]);
    let shown = r.screen.shown().len();
    // The playhead is over the cut before the keyframe is decoded...
    r.counts.gate.hold_from(0);
    drag(&r, 180);
    put_off(&r);
    drag(&r, 210);
    wait_until("the keyframe", || r.counts.gate.waiting() == 1);
    let id = drag(&r, 240);
    r.counts.gate.open();
    near(&r, id);
    assert_eq!(r.screen.shown()[shown..], [Some((2, 360))]);
    // ...or before it is drawn.
    r.screen.gate.hold_from(0);
    drag(&r, 340);
    wait_until("the draw", || r.screen.gate.waiting() == 1);
    let second = drag(&r, 440);
    wait_until("the next keyframe", || waiting(&r, second));
    r.counts.gate.hold_from(0);
    let id = drag(&r, 10);
    r.screen.gate.open();
    wait_until("the keyframe", || r.counts.gate.waiting() == 1);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(r.screen.shown()[shown + 1..], [Some((2, 480))]);
    r.counts.gate.open();
    near(&r, id);
    assert_eq!(r.screen.shown()[shown + 2..], [Some((1, 240))]);
    exact(&r, release(&r, 10), 10);
}

/// Whether what was decoded for request `id` waits for the screen.
fn waiting(r: &Rig, id: u64) -> bool {
    let st = r.engine.shared.lock();
    st.queue.iter().any(|q| q.request == Some(id))
}

#[test]
fn a_slow_screen_shows_the_latest_keyframe_only() {
    let r = slow_files(&one_file(), &[20]);
    let shown = r.screen.shown().len();
    r.screen.gate.hold_from(0);
    drag(&r, 250);
    put_off(&r);
    drag(&r, 370);
    wait_until("the draw", || r.screen.gate.waiting() == 1);
    let mut id = 0;
    for frame in [490, 610, 730, 850] {
        id = drag(&r, frame);
        wait_until("the next keyframe", || waiting(&r, id));
        assert_eq!(r.engine.shared.lock().queue.len(), 1);
    }
    r.screen.gate.open();
    near(&r, id);
    let ends = [Some((1, 360)), Some((1, 840))];
    assert_eq!(r.screen.shown()[shown..], ends);
}

/// `drawn` is `expected`, or has other frames of the same files, less than a group away.
pub(super) fn is_near(drawn: &[Drawn], expected: &[Drawn]) -> bool {
    let near = |(a, b): (&Drawn, &Drawn)| {
        let side = |(a, b): (&(Fill, f32), &(Fill, f32))| match (a, b) {
            ((Fill::File(f, n, grade, lut), share), (Fill::File(g, m, ..), _)) => {
                (Fill::File(*g, *n, *grade, *lut), *share)
                    == (Fill::File(*f, *n, *grade, *lut), b.1)
                    && (n - m).abs() < GOP
            }
            _ => a == b,
        };
        a.dip == b.dip && a.sides.len() == b.sides.len() && a.sides.iter().zip(&b.sides).all(side)
    };
    drawn.len() == expected.len() && drawn.iter().zip(expected).all(near)
}

/// Titles, transitions, opacity and grades are those of the frame at the playhead.
#[test]
fn keyframes_are_drawn_with_every_layer_of_the_frame() {
    let tl = everything();
    let r = slow_files(&tl, &[15, 30, 88, 105]);
    let mut stood_in = 0;
    for n in 0..60 {
        let frame = n * 37 % 108;
        drag(&r, (frame + 50) % 108);
        let id = drag(&r, frame);
        wait_until("an answer", || {
            let i = r.engine.interaction(id).unwrap();
            i.near_shown_ms.or(i.shown_ms).is_some()
        });
        let drawn = unsized_titles(&last_drawn(&r).1);
        let expected = tl.expected(frame);
        assert!(
            is_near(&drawn, &expected),
            "frame {frame}: {drawn:#?} for {expected:#?}"
        );
        stood_in += usize::from(drawn != expected);
    }
    assert!(stood_in > 40, "{stood_in}");
    exact(&r, release(&r, 24), 24);
    assert_eq!(unsized_titles(&last_drawn(&r).1), tl.expected(24));
}

/// Only what is too slow stands in: a file that is all keyframes is exact beside one that isn't.
#[test]
fn each_file_of_a_frame_is_as_exact_as_it_can_be() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 0, 0, 3600);
    let over = tl.place(1, "b.intra", 0, 0, 3600);
    tl.edit(Edit::SetOpacity {
        clip: over,
        opacity: fc_timeline::Opacity::new(0.5),
    });
    let r = slow_files(&tl, &[20]);
    let files = |layers: &[Drawn]| -> Vec<(u32, i64)> {
        let fills = layers.iter().flat_map(|l| &l.sides).map(|(fill, _)| *fill);
        let file = |f| match f {
            Fill::File(source, frame, ..) => Some((source, frame)),
            _ => None,
        };
        fills.filter_map(file).collect()
    };
    dash(&r, 1105);
    let drawn = r.screen.drawn.lock().unwrap().clone();
    let near = [(2, 1105), (1, 1080)];
    assert!(drawn.iter().any(|(_, l)| files(l) == near), "{drawn:?}");
    exact(&r, release(&r, 1105), 1105);
    assert_eq!(files(&last_drawn(&r).1), [(2, 1105), (1, 1105)]);
}

/// A trim sets the timeline as it would leave it with every move, and shows the frame at the edge
/// that moves: also at the end of the timeline, where the playhead is there already.
#[test]
fn an_edge_dragged_over_a_slow_file_shows_keyframes_too() {
    for after in [0, 60] {
        let r = slow_files(&one_file(), &[20]);
        let trim = |frames: i64| {
            let mut tl = Tl::new(1);
            tl.place(0, "a.mov", 0, 0, frames);
            if after > 0 {
                tl.place(0, "b.mov", 0, frames, after);
            }
            tl.set(&r);
            drag(&r, frames - 1)
        };
        seek(&r, 1169);
        // To and fro over the whole file, never to a keyframe itself.
        let moves = Cell::new(0_i64);
        let edge = || 42 + 12 * (moves.get() % 180 - 90).abs();
        wait_until("a keyframe", || {
            moves.set(moves.get() + 1);
            trim(edge());
            let shown = r.screen.shown().last().copied().flatten();
            shown.is_some_and(|(_, frame)| frame % GOP == 0)
        });
        rest(&r);
        r.screen.wait(|s| s.last() == Some(&Some((1, edge() - 1))));
        trim(900);
        exact(&r, release(&r, 899), 899);
        assert_eq!(r.screen.shown().last(), Some(&Some((1, 899))));
        assert_idle(&r);
    }
}

/// Edits, a new grade, a lost device and a hidden viewer in the middle of a drag.
#[test]
fn whatever_happens_on_the_way_the_exact_frame_comes() {
    let mut tl = one_file();
    let r = slow_files(&tl, &[20]);
    // The frame the keyframe stands in for isn't kept over the edit.
    dash(&r, 1105);
    let clip = tl.first_clip();
    tl.edit(Edit::SetOperations {
        clip,
        operations: vec![exposed(1.0).to_operation(1)],
    });
    tl.set(&r);
    rest(&r);
    r.screen.wait(|s| s.last() == Some(&Some((1, 1105))));
    assert_eq!(last_drawn(&r).1, tl.expected(1105));
    // Another file under the same clip.
    dash(&r, 1330);
    let mut other = Tl::new(1);
    other.place(0, "b.mov", 0, 0, 3600);
    other.set(&r);
    rest(&r);
    r.screen.wait(|s| s.last() == Some(&Some((2, 1330))));
    // A device that stops working, and another one.
    dash(&r, 1500);
    r.screen.broken.store(true, Ordering::SeqCst);
    drag(&r, 1700);
    r.screen.notify();
    wait_until("the loss", || r.engine.device_loss().is_some());
    r.screen.replace_device();
    let id = release(&r, 1701);
    r.screen.wait(|s| s.last() == Some(&Some((2, 1701))));
    exact(&r, id, 1701);
    // Hidden, and seen again.
    dash(&r, 2205);
    r.engine.set_video_visible(false);
    release(&r, 2205);
    r.engine.set_video_visible(true);
    r.screen.wait(|s| s.last() == Some(&Some((2, 2205))));
    assert_idle(&r);
}
