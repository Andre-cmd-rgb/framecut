//! The playback engine on the real sinks while their device is lost and replaced, on WARP.
//! What the engine does around it is tested in fc-playback, with fake sinks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_core::{FrameRate, MediaId, Time};
use fc_media::ProviderRegistry;
use fc_playback::trace::Fate;
use fc_playback::{AudioSource, Engine, EngineConfig, ResolvedSource, SourceResolver, VideoSink};
use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
use fc_render::{GuideRect, GuideStyle, OutputEncoding, ViewerGuides};
use fc_timeline::{Edit, Generator, Placement, Project, Sequence, TrackKind};
use fc_titles::{Template, TitleSpec};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_RESET};

use crate::testing::{HiddenWindow, pump, side_by_side_on, solid_timeline, wait_until, warp};
use crate::{D3d11Device, OffscreenSink, RgbaImage, Viewer};

/// The timeline has no files.
#[derive(Debug)]
struct NoFiles;

impl SourceResolver for NoFiles {
    fn preview(&self, _: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
        None
    }
    fn original(&self, _: MediaId) -> Option<ResolvedSource> {
        None
    }
    fn unsupported_color(&self, _: MediaId) -> Option<String> {
        None
    }
    fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
        AudioSource::from_pictures(self, media, original)
    }
}

fn engine(sink: Arc<dyn VideoSink>) -> Engine {
    let machine = MachineInfo {
        physical_cores: 2,
        logical_cpus: 4,
    };
    let profile = fc_power::decide(
        &PowerObservation::DESKTOP,
        UserOverride::AlwaysPluggedIn,
        machine,
    );
    let config = EngineConfig {
        audio: false,
        ..EngineConfig::default()
    };
    let engine = Engine::new(sink, ProviderRegistry::new(), profile, config);
    engine.set_timeline(Arc::new(solid_timeline()), Arc::new(NoFiles));
    engine
}

/// Seeks to `frame` until that is drawn: a seek the loss of a device interrupted counts as
/// failed, though its frame comes later.
fn shows(engine: &Engine, frame: i64) {
    wait_until("a frame sought", || {
        engine.seek(FrameRate::FPS_24.time_of_frame(frame));
        let id = engine.last_interaction().expect("a seek").id;
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            match engine.interaction(id).map(|i| i.fate) {
                Some(Fate::Shown) => return true,
                Some(Fate::Failed) => return false,
                _ => pump(),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    });
}

/// Neither the sink nor the engine keeps a lost device alive.
fn is_let_go(device: Arc<D3d11Device>) {
    let kept = Arc::downgrade(&device);
    drop(device);
    wait_until("the lost device stayed", || kept.strong_count() == 0);
}

#[test]
fn the_viewer_shows_video_again_after_a_lost_device() {
    let parent = HiddenWindow::new();
    let Some(device) = warp() else { return };
    let viewer = Viewer::new(device, parent.id()).unwrap();
    viewer.set_visible(true);
    viewer.set_bounds(0, 0, 64, 48);
    let engine = engine(Arc::clone(&viewer) as Arc<dyn VideoSink>);
    shows(&engine, 10);
    for playing in [false, true] {
        if playing {
            engine.play();
        }
        // The engine has nothing to draw, paused or in a still picture: the word comes from
        // the viewer.
        let old = viewer.device();
        old.watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
        wait_until("another device", || viewer.device().id() != old.id());
        shows(&engine, 20);
        assert_eq!(engine.device_loss(), None);
        assert_eq!(viewer.device().lost(), None);
        is_let_go(old);
    }
}

/// Ten seconds of one color, then ten of another under a title.
fn titled_cut() -> Sequence {
    let mut p = Project::new();
    p.add_sequence("t", FrameRate::FPS_24);
    let track = Edit::AddTrack {
        kind: TrackKind::Video,
        index: None,
    };
    let [colors, titles] = [0, 1].map(|_| p.apply(0, track.clone()).unwrap().track.unwrap());
    let mut title = TitleSpec::new(Template::LowerThird, ["Amina", "Guide"]);
    title.fade_in = Time::ZERO;
    let title = Generator::title(fc_titles::FORMAT_VERSION, title.to_value());
    for (track, at, generator) in [
        (colors, 0, Generator::solid_color([0.2, 0.4, 0.6])),
        (colors, 10, Generator::solid_color([0.7, 0.1, 0.2])),
        (titles, 10, title),
    ] {
        p.apply(
            0,
            Edit::PlaceGenerator {
                tracks: vec![track],
                placement: Placement::Overwrite(Time::from_secs_int(at)),
                generator,
                duration: Time::from_secs_int(10),
            },
        )
        .unwrap();
    }
    p.sequence(0).unwrap().clone()
}

/// Both sides of a cut, each as the viewer shows it alone at that size, until something else
/// is asked for.
#[test]
fn the_viewer_shows_both_sides_of_a_cut_and_then_the_playhead() {
    let parent = HiddenWindow::new();
    let Some(device) = warp() else { return };
    let viewer = Viewer::new(device, parent.id()).unwrap();
    viewer.set_visible(true);
    let window = (328, 180);
    viewer.set_bounds(0, 0, window.0, window.1);
    let places = viewer.places().unwrap();
    let engine = engine(Arc::clone(&viewer) as Arc<dyn VideoSink>);
    engine.set_timeline(Arc::new(titled_cut()), Arc::new(NoFiles));
    viewer.capture(true);
    let at = |frame: i64| FrameRate::FPS_24.time_of_frame(frame);
    let waits = |what: &str, done: &dyn Fn(&RgbaImage) -> bool| {
        wait_until(what, || {
            pump();
            viewer.captured().is_some_and(|picture| done(&picture))
        });
    };
    let alone = |frame: i64| {
        shows(&engine, frame);
        viewer.captured().expect("a picture")
    };
    let whole = alone(5);
    viewer.set_bounds(0, 0, places[0].width, places[0].height);
    let [left, right] = [239, 240].map(alone);
    assert_ne!(left.pixels, right.pixels);
    let (pixels, _) = right.pixels.as_chunks::<4>();
    assert!(pixels.iter().any(|p| *p != pixels[0]), "a title over it");
    viewer.set_bounds(0, 0, window.0, window.1);
    shows(&engine, 5);

    let margin = GuideRect {
        x0: 0.1,
        y0: 0.1,
        x1: 0.9,
        y1: 0.9,
        style: GuideStyle::Outer,
    };
    viewer.set_guides(Some(ViewerGuides {
        rects: vec![margin],
        center_cross: false,
        accent: [1.0; 3],
        line: 1.0,
    }));
    waits("the guides", &|p| p.pixels != whole.pixels);
    let background = [0.06, 0.06, 0.065, 1.0];
    let halves = [Some(&left), Some(&right)];
    let both = side_by_side_on(background, window, places, halves);
    assert!(engine.show_pair(at(239), at(240)));
    waits("both sides, without guides", &|p| p.pixels == both.pixels);
    assert!(viewer.resources().pair_bytes > 0);
    viewer.set_guides(None);
    engine.seek(at(5));
    waits("the picture alone", &|p| p.pixels == whole.pixels);
    assert_eq!(viewer.resources().pair_bytes, 0);

    // The device goes while they are on screen: the playhead's picture comes back on another.
    assert!(engine.show_pair(at(239), at(240)));
    waits("both sides again", &|p| p.pixels == both.pixels);
    let old = viewer.device();
    old.watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
    wait_until("another device", || {
        pump();
        viewer.device().id() != old.id()
    });
    is_let_go(old);
    viewer.capture(true);
    let again = alone(5);
    assert_eq!(again.pixels, whole.pixels);
    assert!(engine.show_pair(at(239), at(240)));
    waits("both sides on it", &|p| p.pixels == both.pixels);
}

#[test]
fn the_offscreen_sink_shows_video_again_after_a_lost_device() {
    let Some(old) = warp() else { return };
    let sink = OffscreenSink::new(Arc::clone(&old), (64, 48)).unwrap();
    let engine = engine(Arc::clone(&sink) as Arc<dyn VideoSink>);
    shows(&engine, 10);
    old.watch().pretend_lost(DXGI_ERROR_DEVICE_RESET);
    // The first draw finds the loss.
    shows(&engine, 20);
    assert_eq!(engine.device_loss(), None);
    assert_ne!(sink.target(OutputEncoding::Rec709).device, old.id());
    is_let_go(old);
}

#[test]
fn an_offscreen_sink_without_a_device_says_so_until_it_is_asked_again() {
    let Some(old) = warp() else { return };
    let sink = OffscreenSink::new(Arc::clone(&old), (64, 48)).unwrap();
    let engine = engine(Arc::clone(&sink) as Arc<dyn VideoSink>);
    shows(&engine, 10);
    sink.fail_replacements(1);
    old.watch().pretend_lost(DXGI_ERROR_DEVICE_RESET);
    engine.seek(FrameRate::FPS_24.time_of_frame(20));
    wait_until("the loss reported", || engine.device_loss().is_some());
    // Nobody draws, so nobody finds another device by chance.
    std::thread::sleep(Duration::from_millis(50));
    let loss = old.lost().expect("the reason").to_string();
    assert_eq!(engine.device_loss().as_deref(), Some(loss.as_str()));
    engine.try_device();
    wait_until("another device", || engine.device_loss().is_none());
    assert_ne!(sink.target(OutputEncoding::Rec709).device, old.id());
    shows(&engine, 30);
    is_let_go(old);
}
