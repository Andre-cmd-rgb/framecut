//! Decoded pictures kept to show again, through the engine.

use super::*;

fn with_cache(bytes: u64) -> PowerProfile {
    PowerProfile {
        frame_cache_bytes: bytes,
        ..profile()
    }
}

/// A rig that keeps decoded pictures, showing the first frame of ten seconds of `a.mov`.
fn keeping() -> (Rig, Arc<Sequence>, Arc<dyn SourceResolver>) {
    let r = rig();
    // A keyframe every second.
    r.counts.gop.store(60, Ordering::SeqCst);
    r.engine.set_profile(with_cache(512 << 20));
    let (seq, resolver) = timeline(&[("a.mov", 600)]);
    r.engine
        .set_timeline(Arc::clone(&seq), Arc::clone(&resolver));
    shown_first(&r);
    (r, seq, resolver)
}

/// Seeks to frame `n`, waits for it and returns how many frames were decoded for it.
fn seek_to(r: &Rig, n: i64) -> u32 {
    r.engine.seek(RATE.time_of_frame(n));
    let i = shown_request(&r.engine, last_id(&r.engine));
    assert_eq!((i.index, i.exact), (n, Some(true)), "{i:?}");
    let (at, next) = (RATE.time_of_frame(n), RATE.time_of_frame(n + 1));
    let ms = |t: Time| Some(t.as_secs_f64() * 1000.0);
    assert_eq!((i.pts_ms, i.next_pts_ms), (ms(at), ms(next)), "the bracket");
    assert_eq!(r.screen.shown().last(), Some(&Some((1, n))));
    i.frames
}

#[test]
fn going_back_over_frames_passed_decodes_nothing() {
    let (r, ..) = keeping();
    assert!(seek_to(&r, 100) >= 100, "decoded through");
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    for n in [99, 98, 50, 3, 0, 77, 100] {
        assert_eq!(seek_to(&r, n), 0, "frame {n}");
    }
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    // Playing on from a kept frame shows every one after it once, in order.
    seek_to(&r, 90);
    let before = r.screen.shown().len();
    r.engine.play();
    let shown = r.screen.wait(|s| s.len() >= before + 20);
    r.engine.pause();
    let played: Vec<i64> = shown[before..].iter().map(|s| s.unwrap().1).collect();
    assert!(played[0] > 90, "{played:?}");
    assert!(played.is_sorted_by(|a, b| a < b), "{played:?}");
    let events = r.engine.trace_events();
    assert!(events.iter().all(|e| e.error.is_none()));
    // Traces go on saying how the file decodes.
    assert!(events.iter().all(|e| &*e.decode_path == "sw:1"));
}

#[test]
fn edits_keep_pictures_and_another_library_forgets_them() {
    let (r, _, resolver) = keeping();
    seek_to(&r, 100);
    // Graded, and cut shorter: the same pictures.
    let graded = GradeParams {
        exposure: 1.0,
        ..GradeParams::default()
    };
    let (seq, _) = timeline_in(&[("a.mov", 300)], &[(0, graded.to_operation(1))]);
    let decoded = || r.counts.decoded.load(Ordering::SeqCst);
    let before = decoded();
    let n = r.screen.shown().len();
    r.engine
        .set_timeline(Arc::clone(&seq), Arc::clone(&resolver));
    r.screen.wait(|s| s.len() > n);
    assert_eq!(seek_to(&r, 40), 0);
    assert_eq!(decoded(), before);
    // The library changed: a file may be another one now.
    let (_, other) = timeline(&[("a.mov", 300)]);
    r.engine.set_timeline(seq, other);
    assert!(seek_to(&r, 30) > 0, "decoded again");
}

#[test]
fn kept_pictures_go_with_the_budget_the_window_and_the_timeline() {
    let live = |r: &Rig| r.counts.live.load(Ordering::SeqCst);
    let (r, seq, resolver) = keeping();
    seek_to(&r, 100);
    assert!(live(&r) >= 100);
    // The frame on screen, and the decoder's two.
    let few = |r: &Rig| wait_until("pictures to go", || live(r) <= 3);
    r.engine.set_profile(with_cache(0));
    few(&r);
    r.engine.set_profile(with_cache(512 << 20));
    seek_to(&r, 200);
    assert!(live(&r) >= 90);
    r.engine.set_video_visible(false);
    few(&r);
    r.engine.set_video_visible(true);
    seek_to(&r, 300);
    assert!(live(&r) >= 90);
    r.engine.clear();
    wait_until("nothing decoded left", || live(&r) == 0);
    r.engine.set_timeline(seq, resolver);
    r.screen.wait(|s| s.last() == Some(&Some((1, 0))));
}
