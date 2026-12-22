//! The end of an engine while its threads are busy.

use std::sync::mpsc::{Receiver, channel};

use super::*;

/// Drops the rig's engine on another thread, which then says so.
fn quit(r: Rig) -> (Arc<Screen>, Arc<Counts>, Receiver<()>) {
    let (screen, counts) = (r.screen.clone(), r.counts.clone());
    let (gone, quit) = channel();
    std::thread::spawn(move || {
        drop(r);
        let _ = gone.send(());
    });
    (screen, counts, quit)
}

/// How long the end of an engine may take here: far more than it should, on a busy machine.
const PATIENCE: Duration = Duration::from_secs(20);

/// Nothing decoded is left, and no decoder.
fn all_closed(counts: &Counts) {
    wait_until("everything closed", || {
        counts.sessions.load(Ordering::SeqCst) == 0 && counts.live.load(Ordering::SeqCst) == 0
    });
}

#[test]
fn quitting_leaves_a_read_behind_that_never_ends() {
    let r = rig();
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.counts.gate.hold_from(30);
    r.engine.set_timeline(seq, resolver);
    r.engine.play();
    wait_until("the read", || r.counts.gate.waiting() == 1);
    let (_, counts, quit) = quit(r);
    quit.recv_timeout(PATIENCE).expect("quitting ends");
    assert_eq!(counts.gate.waiting(), 1);
    // The drive is back: the thread cleans up.
    counts.gate.open();
    all_closed(&counts);
}

#[test]
fn quitting_leaves_a_file_behind_that_never_opens() {
    let r = rig();
    let (seq, resolver) = timeline(&[("a.mov", 60), ("b.mov", 60)]);
    // The one for the next clip, on the opener thread.
    r.counts.open_gate.hold_from(1);
    r.engine.set_timeline(seq, resolver);
    r.engine.play();
    wait_until("the file", || r.counts.open_gate.waiting() == 1);
    let (_, counts, quit) = quit(r);
    quit.recv_timeout(PATIENCE).expect("quitting ends");
    assert_eq!(counts.open_gate.waiting(), 1);
    counts.open_gate.open();
    all_closed(&counts);
}

/// The process must not end while a thread is inside the graphics driver.
#[test]
fn quitting_waits_for_a_draw_however_long_it_takes() {
    let r = rig();
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    r.screen.gate.hold_from(0);
    r.engine.set_timeline(seq, resolver);
    wait_until("the draw", || r.screen.gate.waiting() == 1);
    let (screen, counts, quit) = quit(r);
    let early = quit.recv_timeout(LEAVE_AFTER + Duration::from_millis(500));
    assert!(early.is_err(), "it didn't wait");
    screen.gate.open();
    quit.recv_timeout(PATIENCE).expect("quitting ends");
    all_closed(&counts);
}
