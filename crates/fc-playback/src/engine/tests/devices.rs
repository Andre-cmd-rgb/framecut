//! A graphics device that stops working and is replaced: its decoders and pictures go, and
//! video comes back where it belongs, whatever was going on.

use std::sync::atomic::AtomicBool;

use fc_media::{DeviceLoss, DeviceLossKind, GpuApi, GpuDevice};

use super::*;

/// A device decoders are made on. Lost, they fail, and so does every draw.
#[derive(Debug)]
struct Gpu {
    id: u64,
    lost: AtomicBool,
}

// SAFETY: a null handle: nothing to share.
unsafe impl GpuDevice for Gpu {
    fn api(&self) -> GpuApi {
        GpuApi::Vulkan
    }
    fn native_handle(&self) -> *mut std::ffi::c_void {
        std::ptr::null_mut()
    }
    fn lost(&self) -> Option<DeviceLoss> {
        self.lost.load(Ordering::SeqCst).then_some(DeviceLoss {
            kind: DeviceLossKind::Hung,
            code: 6,
        })
    }
}

const REASON: &str = "the graphics card stopped responding and was reset (0x00000006)";

/// A picture drawn: the device it was drawn on and decoded on, its source, frame and exposure.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shot {
    device: u64,
    made_on: u64,
    source: u32,
    frame: i64,
    exposure: f64,
}

/// A viewer like the platform's: it draws only pictures of the device it has, and replaces a
/// lost one when a test says so.
struct Viewer {
    /// Every device it had; the last is the one now.
    devices: Mutex<Vec<Arc<Gpu>>>,
    shots: Mutex<Vec<Shot>>,
    changed: Condvar,
    listener: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Held by a test, draws wait for it as for a busy display.
    display: Mutex<()>,
    /// Draws begun.
    begun: AtomicUsize,
    /// Draws tried on a lost device, and times it was asked for a background.
    failed: AtomicUsize,
    asked: AtomicUsize,
    /// The next one to ask finds that there is another device.
    ready: AtomicBool,
}

impl Viewer {
    fn device_now(&self) -> Arc<Gpu> {
        Arc::clone(self.devices.lock().unwrap().last().unwrap())
    }

    fn id_of(&self, device: &dyn GpuDevice) -> u64 {
        let devices = self.devices.lock().unwrap();
        let same = |d: &&Arc<Gpu>| std::ptr::addr_eq(Arc::as_ptr(d), device);
        devices.iter().find(same).expect("one of the viewer's").id
    }

    /// The device stops working. Nobody is told.
    fn lose(&self) {
        self.device_now().lost.store(true, Ordering::SeqCst);
    }

    fn replace_quietly(&self) {
        let mut devices = self.devices.lock().unwrap();
        let id = devices.last().map_or(1, |d| d.id + 1);
        devices.push(Arc::new(Gpu {
            id,
            lost: AtomicBool::new(false),
        }));
    }

    fn replace(&self) {
        self.replace_quietly();
        self.notify();
    }

    fn notify(&self) {
        let listener = self.listener.lock().unwrap().clone();
        listener.expect("the engine listens")();
    }

    fn shots(&self) -> Vec<Shot> {
        self.shots.lock().unwrap().clone()
    }

    fn wait(&self, done: impl Fn(&[Shot]) -> bool) -> Vec<Shot> {
        let shots = self.shots.lock().unwrap();
        let limit = Duration::from_secs(5);
        let (shots, timeout) = self
            .changed
            .wait_timeout_while(shots, limit, |s| !done(s))
            .unwrap();
        assert!(!timeout.timed_out(), "timed out; drawn so far: {shots:?}");
        shots.clone()
    }
}

struct Handle(Arc<Viewer>);

impl VideoSink for Handle {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        Some(self.0.device_now())
    }

    fn target(&self, output: OutputEncoding) -> Target {
        let device = self.0.device_now().id;
        Target {
            width: 640,
            height: 360,
            finish: Finish {
                output,
                dither_bits: None,
            },
            matte: [0.0; 3],
            device,
            surface: device,
        }
    }

    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        self.0.begun.fetch_add(1, Ordering::SeqCst);
        drop(self.0.display.lock().unwrap());
        let device = self.0.device_now();
        if plan.target.device != device.id {
            return Err(SinkError::TargetChanged);
        }
        if let Some(loss) = device.lost() {
            self.0.failed.fetch_add(1, Ordering::SeqCst);
            return Err(SinkError::DeviceLost(loss.to_string()));
        }
        let side = plan.slot.layers.first().map(|l| l.a);
        if let Some(side) = side
            && let Input::File { look, .. } = side.input
        {
            let frame = plan.picture(&side).expect("a picture").frame.frame();
            self.0.shots.lock().unwrap().push(Shot {
                device: device.id,
                made_on: frame.layout.format.parse().unwrap(),
                source: frame.width,
                frame: i64::from(frame.visible.x),
                exposure: plan.appearance(look).unwrap().grade.exposure_stops,
            });
            self.0.changed.notify_all();
        }
        Ok(SinkPresent::default())
    }

    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        self.0.asked.fetch_add(1, Ordering::SeqCst);
        let Some(loss) = self.0.device_now().lost() else {
            return Ok(SinkPresent::default());
        };
        if self.0.ready.load(Ordering::SeqCst) {
            self.0.replace();
        }
        Err(SinkError::DeviceLost(loss.to_string()))
    }

    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        *self.0.listener.lock().unwrap() = Some(listener);
    }
}

/// [`Files`] decoded on the viewer's devices; a frame's format names its device (0: none).
struct OnGpu {
    files: Files,
    viewer: Arc<Viewer>,
    /// The devices decoders were opened on.
    opened: Arc<Mutex<Vec<u64>>>,
}

#[derive(Debug)]
struct GpuSession {
    inner: Box<dyn VideoSession>,
    device: Option<Arc<dyn GpuDevice>>,
    id: u64,
}

impl VideoSession for GpuSession {
    fn info(&self) -> &VideoSessionInfo {
        self.inner.info()
    }
    fn seek(&mut self, time: Time) -> Result<(), MediaError> {
        self.inner.seek(time)
    }
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError> {
        self.next_frame_with(&DecodeControl::none())
    }
    fn seek_with(&mut self, time: Time, control: &DecodeControl) -> Result<(), MediaError> {
        self.inner.seek_with(time, control)
    }
    fn next_frame_with(
        &mut self,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        let frame = self.inner.next_frame_with(control)?;
        if self.device.as_ref().is_some_and(|d| d.lost().is_some()) {
            return Err(MediaError::Unsupported("the decoder failed".into()));
        }
        Ok(frame.map(|mut f| {
            f.layout.format = self.id.to_string();
            f
        }))
    }
}

impl std::fmt::Debug for OnGpu {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.files.fmt(f)
    }
}

impl MediaProvider for OnGpu {
    fn name(&self) -> &'static str {
        "gpu"
    }
    fn version(&self) -> String {
        "1".into()
    }
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.files.probe(path)
    }
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        let device = prefs.device.clone();
        let id = device.as_ref().map_or(0, |d| self.viewer.id_of(&**d));
        self.opened.lock().unwrap().push(id);
        let inner = self.files.open_video(path, stream, prefs)?;
        Ok(Box::new(GpuSession { inner, device, id }))
    }
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.files.open_audio(path, stream, format)
    }
}

struct Lab {
    engine: Engine,
    viewer: Arc<Viewer>,
    counts: Arc<Counts>,
    opened: Arc<Mutex<Vec<u64>>>,
    /// The clip of the timeline: `a.mov` from its start, 6000 frames.
    clip: ClipId,
}

/// An engine paused on the first frame of one long clip.
fn lab() -> Lab {
    let viewer = Arc::new(Viewer {
        devices: Mutex::default(),
        shots: Mutex::default(),
        changed: Condvar::new(),
        listener: Mutex::default(),
        display: Mutex::default(),
        begun: AtomicUsize::new(0),
        failed: AtomicUsize::new(0),
        asked: AtomicUsize::new(0),
        ready: AtomicBool::new(false),
    });
    viewer.replace_quietly();
    let counts = Arc::<Counts>::default();
    let opened = Arc::<Mutex<Vec<u64>>>::default();
    let mut providers = ProviderRegistry::new();
    providers.register(Arc::new(OnGpu {
        files: Files {
            counts: Arc::clone(&counts),
            frames: 100_000,
        },
        viewer: Arc::clone(&viewer),
        opened: Arc::clone(&opened),
    }));
    let config = EngineConfig {
        audio: false,
        ..EngineConfig::default()
    };
    let sink = Arc::new(Handle(Arc::clone(&viewer)));
    let engine = Engine::new(sink, providers, profile(), config);
    let (seq, resolver) = timeline(&[("a.mov", 6000)]);
    let clip = seq.tracks_of(TrackKind::Video).next().unwrap().clips()[0].id;
    engine.set_timeline(seq, resolver);
    viewer.wait(|s| s.len() == 1);
    Lab {
        engine,
        viewer,
        counts,
        opened,
        clip,
    }
}

impl Lab {
    fn wait_for_loss(&self) {
        wait_until("the loss", || self.engine.device_loss().is_some());
        assert_eq!(self.engine.device_loss().as_deref(), Some(REASON));
    }

    /// Everything of device 1 is gone, and nothing it made was drawn after picture `before`.
    fn moved_on(&self, before: usize) {
        assert_eq!(self.engine.device_loss(), None);
        for s in &self.viewer.shots()[before..] {
            assert_eq!((s.device, s.made_on), (2, 2), "{s:?}");
        }
        assert_eq!(self.opened.lock().unwrap().last(), Some(&2));
        let old = Arc::downgrade(&self.viewer.devices.lock().unwrap().remove(0));
        wait_until("the old device let go", || old.strong_count() == 0);
    }
}

/// Long enough for anything that shouldn't happen to happen.
fn a_moment() {
    std::thread::sleep(Duration::from_millis(80));
}

#[test]
fn playing_goes_on_at_the_clock_on_the_new_device() {
    let r = lab();
    r.engine.play();
    r.viewer.wait(|s| s.len() >= 10);
    r.viewer.lose();
    r.wait_for_loss();
    let before = r.viewer.shots().len();
    let at = RATE.frame_at(r.engine.position(), Rounding::Down);
    a_moment();
    assert_eq!(r.viewer.shots().len(), before, "nothing is drawn meanwhile");
    assert_eq!(r.engine.state(), PlaybackState::Playing);

    r.viewer.replace();
    let shots = r.viewer.wait(|s| s.len() >= before + 10);
    let frames: Vec<i64> = shots[before..].iter().map(|s| s.frame).collect();
    assert!(frames[0] > at && frames.is_sorted(), "{at}: {frames:?}");
    r.moved_on(before);
}

/// Nobody drew: the decoder's failure is what finds the loss. It is not the file's.
#[test]
fn a_decoder_that_fails_with_its_device_is_no_error_of_the_file() {
    let r = lab();
    r.viewer.lose();
    r.engine.seek(RATE.time_of_frame(100));
    r.wait_for_loss();
    assert_eq!(r.viewer.failed.load(Ordering::SeqCst), 0);
    r.viewer.replace();
    let shots = r.viewer.wait(|s| s.len() == 2);
    assert_eq!((shots[1].source, shots[1].frame), (1, 100));
    r.moved_on(1);
    a_moment();
    assert_eq!(r.viewer.shots().len(), 2, "once");
}

#[test]
fn a_paused_picture_comes_back() {
    let r = lab();
    r.engine.seek(RATE.time_of_frame(30));
    r.viewer.wait(|s| s.len() == 2);
    r.viewer.lose();
    // Something has it drawn again.
    r.viewer.notify();
    r.wait_for_loss();
    r.viewer.replace();
    let shots = r.viewer.wait(|s| s.len() == 3);
    assert_eq!(shots[2].frame, 30);
    r.moved_on(2);
}

/// The device goes while the decoder is on its way to the frame wanted.
#[test]
fn a_seek_reaches_its_frame_on_the_new_device() {
    for playing in [false, true] {
        let r = lab();
        if playing {
            r.engine.play();
            r.viewer.wait(|s| s.len() >= 5);
        }
        r.counts.gop.store(60, Ordering::SeqCst);
        r.counts.set_delay(Duration::from_millis(2));
        let decoded = r.counts.decoded.load(Ordering::SeqCst);
        r.engine.seek(RATE.time_of_frame(3050));
        wait_until("the preroll", || {
            r.counts.decoded.load(Ordering::SeqCst) > decoded + 5
        });
        r.viewer.lose();
        let before = r.viewer.shots().len();
        r.viewer.replace();
        r.counts.set_delay(Duration::ZERO);
        let shots = r.viewer.wait(|s| s.len() > before);
        let first = shots[before].frame;
        if playing {
            assert!((3050..3200).contains(&first), "{first}");
        } else {
            assert_eq!(first, 3050);
        }
        r.moved_on(before);
    }
}

#[test]
fn a_drag_of_the_playhead_ends_where_it_was_let_go() {
    let r = lab();
    r.viewer.lose();
    for n in 1..=20 {
        r.engine
            .scrub(RATE.time_of_frame(n * 10), SeekIntent::Dragging);
        std::thread::sleep(Duration::from_millis(1));
    }
    r.wait_for_loss();
    r.viewer.replace();
    for n in 21..=30 {
        r.engine
            .scrub(RATE.time_of_frame(n * 10), SeekIntent::Dragging);
    }
    r.engine.scrub(RATE.time_of_frame(300), SeekIntent::Settle);
    let shots = r.viewer.wait(|s| s.last().is_some_and(|s| s.frame == 300));
    assert!(shots[1..].iter().all(|s| s.frame >= 200), "{shots:?}");
    r.moved_on(1);
}

#[test]
fn a_grade_drag_goes_on_with_the_newest_grade() {
    let r = lab();
    let exposed = |stops: f64| {
        let grade = GradeParams {
            exposure: stops,
            ..GradeParams::default()
        };
        [(r.clip, grade)]
    };
    let last_is =
        |stops: f64| move |s: &[Shot]| s.last().is_some_and(|s| (s.exposure - stops).abs() < 1e-9);
    r.engine.preview_grades(&exposed(0.5));
    let before = r.viewer.wait(last_is(0.5)).len();
    r.viewer.lose();
    r.engine.preview_grades(&exposed(1.0));
    r.wait_for_loss();
    r.engine.preview_grades(&exposed(1.5));
    a_moment();
    assert_eq!(r.viewer.shots().len(), before);
    r.viewer.replace();
    let shots = r.viewer.wait(last_is(1.5));
    assert_eq!(shots.len(), before + 1, "drawn once, with the newest");
    // The drag goes on without decoding, and its end shows the timeline's own grade.
    let decoded = r.counts.decoded.load(Ordering::SeqCst);
    r.engine.preview_grades(&exposed(2.0));
    r.viewer.wait(last_is(2.0));
    r.engine.end_grade_preview();
    let shots = r.viewer.wait(last_is(0.0));
    assert!(shots.iter().all(|s| s.frame == 0));
    assert_eq!(r.counts.decoded.load(Ordering::SeqCst), decoded);
    r.moved_on(before);
}

/// A sink that couldn't replace its device (a driver being installed) may look again only when
/// something is drawn. Nothing is while there is no video, so what the user does asks for it.
#[test]
fn whoever_uses_the_viewer_makes_it_look_for_a_device_again() {
    let r = lab();
    r.viewer.lose();
    r.viewer.notify();
    r.wait_for_loss();
    let asked = || r.viewer.asked.load(Ordering::SeqCst);
    a_moment();
    let before = asked();
    a_moment();
    assert_eq!(asked(), before, "nobody asks by itself");
    r.engine.seek(RATE.time_of_frame(20));
    wait_until("the question", || asked() > before);
    a_moment();
    assert_eq!(asked(), before + 1, "once");
    r.engine.try_device();
    wait_until("the question", || asked() > before + 1);
    assert!(r.engine.device_loss().is_some());

    r.viewer.ready.store(true, Ordering::SeqCst);
    r.engine.seek(RATE.time_of_frame(30));
    let shots = r.viewer.wait(|s| s.len() == 2);
    assert_eq!(shots[1].frame, 30);
    let before = asked();
    r.engine.try_device();
    a_moment();
    assert_eq!(asked(), before, "it has one");
    r.moved_on(1);
}

/// The frame about to be drawn was decoded on the device the viewer just gave up, and the
/// engine hasn't been told yet.
#[test]
fn pictures_of_one_device_are_never_drawn_on_another() {
    let r = lab();
    r.engine.play();
    r.viewer.wait(|s| s.len() >= 10);
    r.viewer.replace_quietly();
    let shots = r
        .viewer
        .wait(|s| s.iter().filter(|s| s.device == 2).count() >= 10);
    let before = shots.iter().position(|s| s.device == 2).unwrap();
    assert!(shots.iter().all(|s| s.made_on == s.device), "{shots:?}");
    assert!(shots.windows(2).all(|w| w[1].frame >= w[0].frame));
    r.moved_on(before);
}

/// The viewer often says so on the UI thread, also while the display holds up a draw.
#[test]
fn word_of_another_device_waits_for_no_draw() {
    let r = lab();
    let busy = r.viewer.display.lock().unwrap();
    let begun = r.viewer.begun.load(Ordering::SeqCst);
    r.engine.seek(RATE.time_of_frame(10));
    wait_until("a draw", || r.viewer.begun.load(Ordering::SeqCst) > begun);
    let viewer = Arc::clone(&r.viewer);
    let word = std::thread::spawn(move || viewer.replace());
    wait_until("the listener to return", || word.is_finished());
    drop(busy);
    word.join().unwrap();
    let shots = r.viewer.wait(|s| s.len() == 2);
    assert_eq!((shots[1].device, shots[1].frame), (2, 10));
    r.moved_on(1);
}

/// Whoever hears of the loss may react right there.
#[test]
fn the_loss_may_be_answered_with_another_sink() {
    let r = Arc::new(lab());
    let next = Arc::new(Screen::default());
    let heard = Arc::<Mutex<Vec<bool>>>::default();
    let (engine, sink, log) = (Arc::downgrade(&r), Arc::clone(&next), Arc::clone(&heard));
    r.engine.on_device_loss(move |lost| {
        log.lock().unwrap().push(lost.is_some());
        if lost.is_some()
            && let Some(r) = engine.upgrade()
        {
            r.engine.set_sink(Arc::new(Sink(Arc::clone(&sink))));
        }
    });
    r.engine.seek(RATE.time_of_frame(40));
    r.viewer.wait(|s| s.len() == 2);
    r.viewer.lose();
    r.viewer.notify();
    let shown = next.wait(|s| !s.is_empty());
    assert_eq!(shown, [Some((1, 40))]);
    wait_until("the end of the loss", || heard.lock().unwrap().len() == 2);
    assert_eq!(*heard.lock().unwrap(), [true, false]);
}
