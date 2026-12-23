//! The playback engine on the real sinks while their device is lost and replaced, on WARP.
//! What the engine does around it is tested in fc-playback, with fake sinks.

use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_core::{FrameRate, MediaId};
use fc_media::ProviderRegistry;
use fc_playback::trace::Fate;
use fc_playback::{AudioSource, Engine, EngineConfig, ResolvedSource, SourceResolver, VideoSink};
use fc_power::{MachineInfo, PowerObservation, PreviewCeiling, UserOverride};
use fc_render::OutputEncoding;
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_RESET};

use crate::testing::{HiddenWindow, pump, solid_timeline, wait_until, warp};
use crate::{D3d11Device, OffscreenSink, Viewer};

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
