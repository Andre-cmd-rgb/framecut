//! Two frames side by side ([`Engine::show_pair`]).

use fc_timeline::Generator;

use super::anything::{Random, constrained, ungraded, versions};
use super::plans::{Tl, exposed, has_lut, lut_file, title, unsized_titles};
use super::*;

/// What was drawn in each half: the size, and the layers. `None` for an empty half.
type Halves = [Option<DrawnFrame>; 2];

/// A viewer that can show two pictures side by side: each half is a [`Screen`] of its own.
pub(super) struct Split {
    single: Sink,
    half: Sink,
    pairs: Mutex<Vec<Halves>>,
    changed: Condvar,
}

impl Split {
    /// Shows single pictures on `screen` and halves on `half`.
    pub fn of(screen: Arc<Screen>, half: Arc<Screen>) -> Split {
        Split {
            single: Sink(screen),
            half: Sink(half),
            pairs: Mutex::default(),
            changed: Condvar::new(),
        }
    }
}

impl VideoSink for Split {
    fn target(&self, output: OutputEncoding) -> Target {
        self.single.target(output)
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        self.single.show_plan(plan)
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        self.single.show_gap()
    }
    fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        let whole = self.single.target(output);
        Some(Target {
            width: whole.width / 2 - 4,
            height: whole.height / 2 - 2,
            ..whole
        })
    }
    fn show_pair(&self, halves: [Option<&FramePlan<'_>>; 2]) -> Result<SinkPresent, SinkError> {
        if self.single.0.broken.load(Ordering::SeqCst) {
            return Err(SinkError::DeviceLost("the driver stopped".into()));
        }
        let mut drawn: Halves = [None, None];
        for (drawn, plan) in drawn.iter_mut().zip(halves) {
            let Some(plan) = plan else { continue };
            let now = self.pair_target(plan.target.finish.output).unwrap();
            if plan.target != now {
                return Err(SinkError::TargetChanged);
            }
            let half = &self.half.0;
            *half.size.lock().unwrap() = (now.width, now.height);
            half.device.store(now.device, Ordering::SeqCst);
            half.surface.store(now.surface, Ordering::SeqCst);
            self.half.show_plan(plan)?;
            *drawn = half.drawn.lock().unwrap().last().cloned();
        }
        self.pairs.lock().unwrap().push(drawn);
        self.changed.notify_all();
        Ok(SinkPresent::default())
    }
    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.single.on_target_change(listener);
    }
}

struct Lab {
    engine: Engine,
    screen: Arc<Screen>,
    split: Arc<Split>,
    counts: Arc<Counts>,
    positions: Arc<Mutex<Vec<Time>>>,
}

fn lab_on(screen: Screen) -> Lab {
    lab_by(Timer::default(), screen)
}

fn lab_by(timer: Timer, screen: Screen) -> Lab {
    let counts = Arc::new(Counts::default());
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(Files {
        counts: Arc::clone(&counts),
        frames: 100_000,
    }));
    let screen = Arc::new(screen);
    let split = Arc::new(Split {
        single: Sink(Arc::clone(&screen)),
        half: Sink(Arc::default()),
        pairs: Mutex::default(),
        changed: Condvar::new(),
    });
    let config = EngineConfig {
        audio: false,
        ..EngineConfig::default()
    };
    let sink = Arc::clone(&split) as Arc<dyn VideoSink>;
    let clock = EngineClock::new(None, Arc::new(ClockLink::by(timer.clone())));
    let engine = Engine::by(timer, clock, None, sink, providers, profile(), config);
    let positions = Arc::new(Mutex::new(Vec::new()));
    let p = Arc::clone(&positions);
    engine.on_position(move |t, _| p.lock().unwrap().push(t));
    Lab {
        engine,
        screen,
        split,
        counts,
        positions,
    }
}

/// Two files with a cut at frame 60, and room to slip and roll: `a.mov` from its frame 100,
/// `b.mov` from its frame 500.
fn cut() -> Tl {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 100, 0, 60);
    tl.place(0, "b.mov", 500, 60, 60);
    tl
}

/// An engine paused on frame 10 of `tl`.
fn lab(tl: &Tl) -> Lab {
    let r = lab_on(Screen::default());
    tl.set_in(&r.engine);
    r.engine.seek(RATE.time_of_frame(10));
    r.wait_single(|s| s.last() == Some(&Some((1, 110))));
    r
}

/// The topmost file's (source, frame) in a half, `None` without one.
fn file(half: &Option<DrawnFrame>) -> Option<(u32, i64)> {
    let (_, layers) = half.as_ref()?;
    let sides = layers.iter().flat_map(|l| &l.sides);
    sides
        .filter_map(|(fill, _)| match fill {
            Fill::File(source, frame, ..) => Some((*source, *frame)),
            _ => None,
        })
        .next()
}

type Files2 = [Option<(u32, i64)>; 2];

impl Lab {
    fn show(&self, left: i64, right: i64) -> bool {
        (self.engine).show_pair(RATE.time_of_frame(left), RATE.time_of_frame(right))
    }

    fn pairs(&self) -> Vec<Files2> {
        let pairs = self.split.pairs.lock().unwrap();
        pairs.iter().map(|p| p.each_ref().map(file)).collect()
    }

    fn last_pair(&self) -> Halves {
        self.split.pairs.lock().unwrap().last().cloned().unwrap()
    }

    fn wait_pairs(&self, done: impl Fn(&[Files2]) -> bool) -> Vec<Files2> {
        wait_until("a pair", || done(&self.pairs()));
        self.pairs()
    }

    fn wait_pair(&self, left: (u32, i64), right: (u32, i64)) {
        self.wait_pairs(|p| p.last() == Some(&[Some(left), Some(right)]));
    }

    /// Waits for a pair with nothing missing.
    fn wait_whole(&self) {
        wait_until("both sides", || {
            let pairs = self.split.pairs.lock().unwrap();
            pairs.last().is_some_and(|p| p.iter().all(Option::is_some))
        });
    }

    fn wait_single(&self, done: impl Fn(&[Option<(u32, i64)>]) -> bool) {
        self.screen.wait(done);
    }

    fn singles(&self) -> usize {
        self.screen.shown().len()
    }
}

/// Long enough for anything that shouldn't happen to happen.
fn a_moment() {
    std::thread::sleep(Duration::from_millis(80));
}

#[test]
fn each_side_is_shown_as_soon_as_it_is_there() {
    let r = lab(&cut());
    let singles = r.singles();
    let positions = r.positions.lock().unwrap().len();
    r.counts.gate.hold_from(500);
    assert!(r.show(59, 60));
    r.wait_pairs(|p| p == [[Some((1, 159)), None]]);
    a_moment();
    assert_eq!(r.pairs().len(), 1, "once");
    r.counts.gate.open();
    r.wait_pairs(|p| p.len() == 2);
    r.wait_pair((1, 159), (2, 500));
    // The same again is nothing new.
    assert!(r.show(59, 60));
    a_moment();
    assert_eq!(r.pairs().len(), 2);
    assert_eq!(r.singles(), singles, "not one alone meanwhile");
    assert_eq!(r.engine.position(), RATE.time_of_frame(10));
    assert_eq!(r.engine.state(), PlaybackState::Paused);
    assert_eq!(r.positions.lock().unwrap().len(), positions);
    // Times count down to the frame they are in, inside the timeline.
    let half = RATE.frame_duration().scale(Rational::new(1, 2));
    let left = Time::ZERO - RATE.time_of_frame(3);
    assert!(r.engine.show_pair(left, RATE.time_of_frame(70) + half));
    r.wait_pair((1, 100), (2, 510));
    assert!(r.show(118, 500));
    r.wait_pair((2, 558), (2, 559));
}

/// However fast the edge moves, frames nobody waits for any more aren't decoded, except the
/// one in flight, which is shown on the way.
#[test]
fn only_the_newest_frames_count() {
    let r = lab(&cut());
    r.counts.gate.hold_from(100);
    assert!(r.show(20, 80));
    wait_until("the left side", || r.counts.gate.waiting() == 1);
    for n in 0..30 {
        assert!(r.show(21 + n, 81 + n));
    }
    // The left side goes on, and the right one is next.
    r.counts.gate.hold_from(500);
    r.wait_pairs(|p| p == [[Some((1, 120)), None]]);
    r.counts.gate.open();
    r.wait_pair((1, 150), (2, 550));
    a_moment();
    let pairs = r.pairs();
    let lefts: HashSet<_> = pairs.iter().filter_map(|p| p[0]).collect();
    let rights: HashSet<_> = pairs.iter().filter_map(|p| p[1]).collect();
    assert_eq!((lefts.len(), rights.len()), (2, 1), "{pairs:?}");
}

/// A decoder slower than the pointer never leaves one half behind.
#[test]
fn both_halves_keep_moving_during_a_drag() {
    let r = lab(&cut());
    r.counts.set_delay(Duration::from_millis(5));
    let mut n = 0;
    let deadline = Instant::now() + Duration::from_secs(5);
    let seen = |side: usize| {
        let pairs = r.pairs();
        let frames: HashSet<_> = pairs.iter().filter_map(|p| p[side]).collect();
        frames.len()
    };
    while seen(0) < 6 || seen(1) < 6 {
        assert!(Instant::now() < deadline, "{:?}", r.pairs());
        n = (n + 1) % 50;
        assert!(r.show(n, 60 + n));
        std::thread::sleep(Duration::from_millis(1));
    }
    r.show(30, 90);
    r.wait_pair((1, 130), (2, 530));
}

/// Each move of a drag edits the timeline first.
#[test]
fn an_edit_shows_the_frames_of_the_new_timeline_and_no_single_picture_between() {
    let r = lab(&cut());
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
    let singles = r.singles();
    // The cut rolls on: the clips keep their pictures' places.
    let rolled = |by: i64| {
        let mut tl = Tl::new(2);
        tl.place(0, "a.mov", 100, 0, 60 + by);
        tl.place(0, "b.mov", 500 + by, 60 + by, 60 - by);
        tl
    };
    for by in 1..=20 {
        rolled(by).set_in(&r.engine);
        assert!(r.show(59 + by, 60 + by));
        if by % 3 == 0 {
            std::thread::sleep(Duration::from_millis(3));
        }
    }
    r.wait_pair((1, 179), (2, 520));
    // The same frames of another timeline are other pictures: a slip.
    let mut slipped = Tl::new(2);
    slipped.place(0, "a.mov", 107, 0, 80);
    slipped.place(0, "b.mov", 520, 80, 40);
    slipped.set_in(&r.engine);
    r.wait_pair((1, 186), (2, 520));
    // A shorter one has a last frame earlier.
    let mut short = Tl::new(2);
    short.place(0, "a.mov", 100, 0, 5);
    short.set_in(&r.engine);
    r.wait_pair((1, 104), (1, 104));
    a_moment();
    assert_eq!(r.singles(), singles);
    assert_eq!(r.engine.position(), RATE.time_of_frame(4), "inside it");
    // Then the frame at the playhead, of the timeline as it is.
    r.engine.seek(r.engine.position());
    r.wait_single(|s| s.len() == singles + 1 && s[singles] == Some((1, 104)));
}

/// Whatever ends a pair has the single picture shown again, and what the pair held let go.
#[test]
fn everything_else_brings_the_single_picture_back() {
    type End = fn(&Lab);
    let at = |n: i64| RATE.time_of_frame(n);
    let ends: [(&str, End, i64); 9] = [
        ("ending it", |r| r.engine.end_pair(), 110),
        ("a seek", |r| r.engine.seek(RATE.time_of_frame(10)), 110),
        (
            "a drag of the playhead",
            |r| {
                r.engine.scrub(RATE.time_of_frame(33), SeekIntent::Dragging);
            },
            133,
        ),
        (
            "a settle where the playhead is",
            |r| r.engine.scrub(RATE.time_of_frame(10), SeekIntent::Settle),
            110,
        ),
        ("a step", |r| r.engine.step(1), 111),
        (
            "hiding the video",
            |r| {
                r.engine.set_video_visible(false);
                assert!(!r.show(59, 60), "not while hidden");
                r.engine.set_video_visible(true);
            },
            110,
        ),
        ("another device", |r| r.screen.replace_device(), 110),
        (
            "a lost device",
            |r| {
                r.screen.broken.store(true, Ordering::SeqCst);
                r.screen.notify();
                wait_until("the loss", || r.engine.device_loss().is_some());
                assert!(!r.show(59, 60), "not without a device");
                r.screen.replace_device();
            },
            110,
        ),
        (
            "another sink",
            |r| r.engine.set_sink(Arc::new(Sink(Arc::clone(&r.screen)))),
            110,
        ),
    ];
    for (what, end, frame) in ends {
        let r = lab(&cut());
        assert!(r.show(59, 60));
        r.wait_pair((1, 159), (2, 500));
        let (singles, pairs) = (r.singles(), r.pairs().len());
        end(&r);
        wait_until(what, || {
            r.screen.shown()[singles..].iter().flatten().last() == Some(&(1, frame))
        });
        a_moment();
        let shown = r.screen.shown()[singles..].iter().flatten().count();
        assert_eq!(shown, 1, "{what}: once");
        assert_eq!(r.pairs().len(), pairs, "{what}");
        assert_eq!(r.engine.position(), at(frame - 100), "{what}");
        // The picture on screen, and what the decoders of both files have.
        let live = r.counts.live.load(Ordering::SeqCst);
        assert!(live <= 5, "{what}: {live} frames alive");
    }
}

/// A pair ends a drag of the playhead over files that decode slowly, whose keyframes are shown:
/// both halves are exact, and so is the first picture after them.
#[test]
fn a_pair_ends_a_drag_that_shows_keyframes() {
    let timer = Timer::by_hand();
    let r = lab_by(timer.clone(), Screen::default());
    r.counts.gop.store(120, Ordering::SeqCst);
    r.counts.keyframes.store(true, Ordering::SeqCst);
    *r.counts.takes.lock().unwrap() = Some((timer.clone(), Duration::from_millis(10)));
    let mut tl = Tl::new(1);
    tl.place(0, "a.mov", 0, 0, 3600);
    tl.set_in(&r.engine);
    // Which tells how slow it is.
    r.engine.seek(RATE.time_of_frame(20));
    r.wait_single(|s| s.last() == Some(&Some((1, 20))));
    for frame in [1000, 1070] {
        timer.advance(Duration::from_millis(16));
        let at = RATE.time_of_frame(frame);
        r.engine.scrub(at, SeekIntent::Dragging);
    }
    r.wait_single(|s| s.last() == Some(&Some((1, 1080))));
    let singles = r.singles();
    // No time passes any more: the drag didn't rest.
    *r.counts.takes.lock().unwrap() = None;
    assert!(r.show(700, 701));
    r.wait_pair((1, 700), (1, 701));
    r.engine.end_pair();
    r.wait_single(|s| s.len() > singles);
    assert_eq!(r.screen.shown()[singles..], [Some((1, 1070))]);
    assert_eq!(r.engine.position(), RATE.time_of_frame(1070));
}

#[test]
fn playing_from_a_pair_starts_at_the_playhead() {
    let r = lab(&cut());
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
    let (singles, pairs) = (r.singles(), r.pairs().len());
    r.engine.play();
    assert!(!r.show(20, 80), "not while playing");
    r.wait_single(|s| s.len() >= singles + 20);
    let shown = r.screen.shown()[singles..].to_vec();
    assert_eq!(shown[0], Some((1, 110)));
    assert!(shown.is_sorted(), "{shown:?}");
    assert_eq!(r.pairs().len(), pairs);
}

#[test]
fn closing_the_timeline_or_another_rate_ends_a_pair() {
    let r = lab(&cut());
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
    let cleared = r.screen.cleared.load(Ordering::SeqCst);
    r.engine.clear();
    wait_until("the background", || {
        r.screen.cleared.load(Ordering::SeqCst) > cleared
    });
    assert!(!r.show(59, 60), "without a timeline");
    wait_until("the frames let go", || {
        r.counts.live.load(Ordering::SeqCst) == 0
    });

    let r = lab(&cut());
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
    let singles = r.singles();
    let mut p = Project::new();
    let seq = p.add_sequence("t", FrameRate::FPS_24);
    let seq = Arc::new(p.sequence(seq).unwrap().clone());
    r.engine.set_timeline(seq, Arc::new(Names(Vec::new())));
    r.wait_single(|s| s.len() == singles + 1);
}

#[test]
fn a_sink_with_room_for_one_picture_keeps_it() {
    let tl = cut();
    let r = rig();
    tl.set(&r);
    shown_first(&r);
    let at = RATE.time_of_frame(59);
    assert!(!r.engine.show_pair(at, at));
    a_moment();
    assert_eq!(r.screen.shown().len(), 1);
}

/// What the picture alone shows then: the other layers, without it.
#[test]
fn a_side_that_cannot_be_decoded_shows_what_the_picture_alone_shows() {
    let mut tl = Tl::new(2);
    tl.place(0, "a.mov", 100, 0, 60);
    // Its frame 5 is the broken one.
    tl.place(0, "bad.mov", FAIL_AT, 60, 1);
    tl.place(0, "offline.mov", 0, 61, 60);
    let r = lab(&tl);
    let alone = |n: i64| {
        r.engine.seek(RATE.time_of_frame(n));
        wait_until("the seek", || r.engine.position() == RATE.time_of_frame(n));
        wait_until("the picture", || {
            let done = r.engine.last_interaction().map(|i| i.fate);
            matches!(done, Some(Fate::Shown | Fate::Failed))
        });
        r.screen.drawn.lock().unwrap().last().cloned().unwrap().1
    };
    for n in [60, 61] {
        let alone = alone(n);
        let before = r.pairs().len();
        assert!(r.show(59, n));
        wait_until("both sides", || {
            let pairs = r.split.pairs.lock().unwrap();
            pairs.len() > before && pairs.last().unwrap().iter().all(Option::is_some)
        });
        let [left, right] = r.last_pair();
        assert_eq!(file(&left), Some((1, 159)));
        assert_eq!(right.unwrap().1, alone, "frame {n}");
    }
}

/// Looks and titles belong to each half, at its size, and change without decoding.
#[test]
fn halves_have_their_grades_and_titles_and_follow_the_viewer() {
    let mut tl = cut();
    let clip = tl.first_clip();
    let titled = tl.generator(1, title("Amina"), 60, 60);
    let r = lab(&tl);
    let singles = r.singles();
    assert!(r.show(59, 60));
    r.wait_whole();
    let [left, right] = r.last_pair().map(Option::unwrap);
    assert_eq!((left.0, right.0), ((316, 178), (316, 178)));
    assert_eq!(unsized_titles(&left.1), tl.expected(59));
    assert_eq!(unsized_titles(&right.1), tl.expected(60));
    let width = |half: &DrawnFrame| match half.1[0].sides[0].0 {
        Fill::Title(width, _) => width,
        fill => panic!("{fill:?}"),
    };
    let small = width(&right);

    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    let before = r.pairs().len();
    r.engine.preview_grades(&[(clip, exposed(1.5))]);
    wait_until("the grade", || r.pairs().len() > before);
    let [left, right] = r.last_pair().map(Option::unwrap);
    assert_eq!(left.1[0].sides[0].0, Fill::File(1, 159, 1.5, false));
    assert_eq!(unsized_titles(&right.1), tl.expected(60));

    // One that neither half shows changes nothing.
    r.engine
        .preview_grades(&[(clip, exposed(1.5)), (titled, exposed(1.0))]);
    a_moment();
    assert_eq!(r.pairs().len(), before + 1);

    // Another size: both halves together, once their title is there.
    r.screen.resize(1280, 720);
    wait_until("the size", || r.pairs().len() > before + 1);
    let [left, right] = r.last_pair().map(Option::unwrap);
    assert_eq!((left.0, right.0), ((636, 358), (636, 358)));
    assert!(width(&right) > small * 3 / 2);
    // Shown again after being covered.
    r.screen.notify();
    wait_until("the picture again", || r.pairs().len() > before + 2);
    a_moment();
    assert_eq!(r.pairs().len(), before + 3, "once for each change");
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    assert_eq!(r.singles(), singles);
}

/// A saved grade's LUT arrives while the pair is on screen.
#[test]
fn a_lut_that_loads_reaches_the_half_that_waits_for_it() {
    let lut = lut_file("pair.cube");
    let mut tl = cut();
    let r = lab(&tl);
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
    let graded = GradeParams {
        lut: Some(lut.clone()),
        ..exposed(1.0)
    };
    tl.edit(Edit::SetOperations {
        clip: tl.first_clip(),
        operations: vec![graded.to_operation(1)],
    });
    let left = || has_lut(&r.last_pair()[0].as_ref().unwrap().1);
    let shared = &r.engine.shared;
    let loading = shared.luts.hold(&lut);
    tl.set_in(&r.engine);
    wait_until("the opener on the LUT", || shared.opener.loads_lut(&lut));
    a_moment();
    assert_eq!(left(), Some((0.0, false)), "the look before meanwhile");
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    drop(loading);
    wait_until("the look", || left() == Some((1.0, true)));
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    let _ = std::fs::remove_file(lut);
}

/// The device goes while a side is decoded or drawn: nothing made on it is drawn later.
#[test]
fn a_device_lost_during_a_drag_of_an_edge_brings_the_playhead_back() {
    let r = lab(&cut());
    let singles = r.singles();
    r.counts.set_delay(Duration::from_millis(1));
    for n in 0..40 {
        if n == 20 {
            r.screen.broken.store(true, Ordering::SeqCst);
        }
        let shown = r.show(n, 60 + n);
        assert!(shown || n >= 20);
        std::thread::sleep(Duration::from_millis(3));
    }
    wait_until("the loss", || r.engine.device_loss().is_some());
    let pairs = r.pairs().len();
    r.screen.replace_device();
    wait_until("the picture", || {
        r.screen.shown()[singles..].iter().flatten().last() == Some(&(1, 110))
    });
    assert_eq!(r.pairs().len(), pairs);
    // And the next move has a pair again.
    assert!(r.show(59, 60));
    r.wait_pair((1, 159), (2, 500));
}

#[test]
fn a_pair_on_screen_wakes_nobody() {
    let mut tl = cut();
    tl.generator(1, Generator::solid_color([0.2, 0.4, 0.6]), 60, 10);
    let r = lab(&tl);
    assert!(r.show(59, 60));
    r.wait_whole();
    a_moment();
    let sleeps = || r.engine.shared.sleeps.load(Ordering::Relaxed);
    let before = (sleeps(), r.pairs().len());
    a_moment();
    assert_eq!((sleeps(), r.pairs().len()), before);
}

/// Whatever happens in whatever order, both halves and the single picture are always right, and
/// the last request is what stays on screen.
#[test]
fn anything_in_any_order_ends_with_the_pair_or_the_picture_asked_for_last() {
    let versions = versions();
    for seed in 1..=10u64 {
        let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let r = lab_on(Screen::default());
        r.counts.set_delay(Duration::from_micros(200));
        r.counts.gop.store(12, Ordering::SeqCst);
        let mut now = &versions[0];
        now.set_in(&r.engine);
        for round in 0..6 {
            for _ in 0..25 {
                let mut at = || random.below(115) as i64;
                let (a, b) = (at(), at());
                match random.below(16) {
                    0..=6 => _ = r.show(a, b),
                    7 | 8 => {
                        now = &versions[random.below(3) as usize];
                        now.set_in(&r.engine);
                        r.show(a, b);
                    }
                    9 => r.engine.seek(RATE.time_of_frame(a)),
                    10 => (r.engine).scrub(RATE.time_of_frame(a), SeekIntent::Dragging),
                    11 => r.engine.play(),
                    12 => r.engine.pause(),
                    13 => r.screen.resize(600 + 2 * random.below(9) as u32, 360),
                    14 => match random.below(4) {
                        0 => {
                            r.screen.broken.store(true, Ordering::SeqCst);
                            r.screen.notify();
                        }
                        1 => r.screen.replace_device(),
                        2 => r.engine.set_profile(constrained()),
                        _ => r.engine.set_profile(profile()),
                    },
                    _ => {
                        r.engine.set_video_visible(random.below(3) > 0);
                        r.engine.preview_grades(&[(now.first_clip(), exposed(1.0))]);
                        r.engine.end_grade_preview();
                    }
                }
                if random.below(3) == 0 {
                    std::thread::sleep(Duration::from_micros(random.below(8000)));
                }
            }
            // The dust settles.
            r.screen.replace_device();
            r.engine.set_video_visible(true);
            r.engine.pause();
            let end = r.engine.shared.lock().end as u64;
            let (a, b) = (random.below(end) as i64, random.below(end) as i64);
            let what = format!("seed {seed} round {round}: {a} and {b}");
            let pairs = r.pairs().len();
            let pairs = if round % 2 == 0 {
                assert!(r.show(a, b), "{what}");
                let want = [a, b].map(|n| Some(now.expected(n)));
                wait_until(&what, || {
                    let drawn = r.split.pairs.lock().unwrap();
                    // Not one from before.
                    let last = drawn[pairs..].last().map(|p| {
                        p.each_ref()
                            .map(|half| half.as_ref().map(|(_, l)| unsized_titles(l)))
                    });
                    last.as_ref() == Some(&want)
                });
                None
            } else {
                r.engine.seek(RATE.time_of_frame(a));
                wait_until(&what, || {
                    let answered = |i: Interaction| i.fate == Fate::Shown;
                    r.engine.last_interaction().is_some_and(answered)
                });
                let drawn = r.screen.drawn.lock().unwrap().last().cloned().unwrap().1;
                assert_eq!(unsized_titles(&drawn), now.expected(a), "{what}");
                assert_eq!(r.engine.position(), RATE.time_of_frame(a), "{what}");
                Some(r.pairs().len())
            };
            let singles = r.singles();
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(r.singles(), singles, "{what}: another picture followed");
            if let Some(pairs) = pairs {
                assert_eq!(r.pairs().len(), pairs, "{what}: a pair followed");
            }
        }
        for screen in [&*r.screen, &*r.split.half.0] {
            for (n, layers) in screen.plans.lock().unwrap().iter() {
                let drawn = ungraded(layers);
                assert!(
                    versions.iter().any(|v| ungraded(&v.expected(*n)) == drawn),
                    "seed {seed}: frame {n} was drawn as {drawn:#?}"
                );
            }
        }
        let counts = Arc::clone(&r.counts);
        drop(r);
        assert_eq!(counts.sessions.load(Ordering::SeqCst), 0);
        assert_eq!(counts.live.load(Ordering::SeqCst), 0);
    }
}

/// Four translucent layers, cut together from one format to another, so that no decoder serves
/// both sides: the pictures of a few moves, held by a viewer that takes long to draw, leave no
/// room for as many decoders as a side has layers.
#[test]
fn a_viewer_behind_the_edge_costs_no_layer() {
    let mut tl = Tl::new(4);
    for t in 0..4 {
        let from = 200 * t as i64;
        let left = tl.place(t, "a.mov", 100 + from, 0, 60);
        let right = tl.place(t, "b.alt", 500 + from, 60, 60);
        for clip in [left, right] {
            tl.edit(Edit::SetOpacity {
                clip,
                opacity: fc_timeline::Opacity::new(0.5),
            });
        }
    }
    let r = lab_on(Screen::default());
    tl.set_in(&r.engine);
    assert!(r.show(20, 80));
    r.wait_whole();
    let half = &r.split.half.0;
    half.gate.hold_from(half.shown().len() as i64);
    for n in 1..=4 {
        assert!(r.show(20 + n, 80 + n));
        wait_until("the draw", || half.gate.waiting() == 1);
        wait_until("both sides decoded", || {
            let st = r.engine.shared.lock();
            let sides = st.pair.as_ref().map(|p| &p.sides);
            sides.is_some_and(|sides| {
                let index = |i: usize| sides[i].as_ref().map(|s| s.slot.index);
                (index(0), index(1)) == (Some(20 + n), Some(80 + n))
            })
        });
    }
    half.gate.open();
    r.wait_pairs(|p| p.last() == Some(&[Some((1, 724)), Some((2, 1124))]));
    for (n, layers) in half.plans.lock().unwrap().iter() {
        assert_eq!(*layers, tl.expected(*n), "frame {n}");
    }
}
