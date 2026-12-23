//! Renderer caches against synthetic decoder-like textures. Needs a Direct3D 11
//! device (WARP will do), no footage. Offscreen only.
#![cfg(windows)]

mod common;

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fc_color::{BitDepth, Lut3d, ProfileRegistry, Range, YuvMatrix};
use fc_core::Time;
use fc_gpu_d3d11::{D3d11Device, OffscreenSink, RenderLook, Renderer};
use fc_media::{
    ChromaSubsampling, ColorTags, DecodePath, FrameData, GpuApi, GpuSurface, NativeTexture,
    PixelLayout, Rect, VideoFrame, VideoSessionInfo,
};
use fc_render::{ColorSetup, GradeSettings, LutInput, LutSetup, OutputEncoding};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{IUnknown_Vtbl, Interface};

use common::{device, skipped};

/// How the pictures these tests make up were decoded.
fn decoded() -> Arc<VideoSessionInfo> {
    Arc::new(VideoSessionInfo {
        provider: "test",
        decoder: "made up".into(),
        path: DecodePath::Software { threads: 1 },
        fallback_reason: None,
    })
}

const SIZE: u32 = 64;

/// A shader-readable NV12 texture array, like a decoder's surface pool.
#[derive(Debug)]
struct Surface(ID3D11Texture2D);

// SAFETY: Direct3D 11 resources are free-threaded.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

// SAFETY: `native` is the texture this surface holds a reference to.
unsafe impl GpuSurface for Surface {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn native(&self) -> NativeTexture {
        NativeTexture {
            handle: self.0.as_raw(),
            slice: 0,
        }
    }
}

fn pool(dev: &D3d11Device) -> Option<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: SIZE,
        Height: SIZE,
        MipLevels: 1,
        ArraySize: 2,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor, no initial data.
    match unsafe {
        dev.raw_device()
            .CreateTexture2D(&desc, None, Some(&mut tex))
    } {
        Ok(()) => tex,
        Err(e) => {
            skipped(format_args!(
                "NV12 textures: not shader-readable here ({e})"
            ));
            None
        }
    }
}

fn frame(texture: &ID3D11Texture2D) -> VideoFrame {
    VideoFrame {
        stream: 0,
        pts: Time::ZERO,
        duration: None,
        width: SIZE,
        height: SIZE,
        visible: Rect {
            x: 0,
            y: 0,
            width: SIZE,
            height: SIZE,
        },
        layout: PixelLayout {
            format: "nv12".into(),
            bit_depth: 8,
            chroma: ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        },
        color: ColorTags::UNKNOWN,
        data: FrameData::Gpu(Arc::new(Surface(texture.clone()))),
    }
}

fn look(grade: GradeSettings) -> RenderLook {
    let profile = ProfileRegistry::with_builtins()
        .get("apple-log")
        .unwrap()
        .clone();
    let color = ColorSetup::from_profile(
        &profile,
        Some(YuvMatrix::Bt709),
        Some(Range::Limited),
        BitDepth::EIGHT,
    );
    RenderLook {
        color,
        grade,
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    }
}

/// The one file of a timeline.
#[derive(Debug)]
struct OneFile;

impl fc_playback::SourceResolver for OneFile {
    fn preview(
        &self,
        media: fc_core::MediaId,
        _: fc_power::PreviewCeiling,
    ) -> Option<fc_playback::ResolvedSource> {
        self.original(media)
    }
    fn original(&self, _: fc_core::MediaId) -> Option<fc_playback::ResolvedSource> {
        Some(fc_playback::ResolvedSource {
            path: "a.mov".into(),
            version: None,
            stream: 0,
            rotation: 0,
            color: look(GradeSettings::default()).color,
            start: Time::ZERO,
            rounded: None,
            audio_stream: None,
            pixel_aspect: (1, 1),
            is_proxy: false,
        })
    }
    fn unsupported_color(&self, _: fc_core::MediaId) -> Option<String> {
        None
    }
    fn audio(&self, media: fc_core::MediaId, original: bool) -> Option<fc_playback::AudioSource> {
        fc_playback::AudioSource::from_pictures(self, media, original)
    }
}

/// Shows a timeline of one clip in `sink`, with `texture` as its decoded frame.
fn show(sink: &OffscreenSink, texture: &ID3D11Texture2D) {
    use fc_playback::plan::{
        Evaluator, FramePool, LookTable, Picture, PictureKey, PictureState, Program, Resolve,
        Sources, TitleBindings, bind,
    };
    use fc_timeline::{Edit, NewClip, Project, TrackKind};
    let mut p = Project::new();
    p.add_sequence("t", fc_core::FrameRate::FPS_24);
    let add = Edit::AddTrack {
        kind: TrackKind::Video,
        index: None,
    };
    let track = p.apply(0, add).unwrap().track.unwrap();
    let media = p.add_media("a.mov");
    let append = Edit::Append {
        tracks: vec![track],
        clip: NewClip::new(media, Time::ZERO, Time::from_secs_int(1)),
    };
    p.apply(0, append).unwrap();
    let program = Program::compile(Arc::new(p.sequence(0).unwrap().clone()), None);
    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(0, 1, &mut slot);
    let mut sources = Sources::new(Resolve::Original);
    sources.resolve_slot(&mut slot, &OneFile);
    let request = slot.requests[0];
    slot.pictures[0] = PictureState::Ready(Picture {
        key: PictureKey {
            source: request.source.unwrap(),
            pts: request.wanted_pts,
            serial: 0,
        },
        actual_pts: request.wanted_pts,
        frame: FramePool::new(1).lease(frame(texture)),
        rotation: 0,
        pixel_aspect: (1, 1),
        decoded: decoded(),
    });
    let mut looks = LookTable::new(&program, None);
    let luts = fc_playback::grade::LutCache::default();
    looks.prepare(&slot, &program, &sources, &luts);
    let titles = TitleBindings::empty();
    let target = sink.target(OutputEncoding::Rec709);
    sink.show_plan(&bind(&slot, &looks, &titles, target))
        .unwrap();
}

/// The public reference count of a COM object.
fn refs(object: &impl Interface) -> u32 {
    let raw = object.as_raw();
    // SAFETY: `raw` is a live COM object; AddRef and Release are balanced.
    unsafe {
        let vtable = &**(raw as *const *const IUnknown_Vtbl);
        (vtable.AddRef)(raw);
        (vtable.Release)(raw)
    }
}

#[test]
fn views_of_a_closed_decoders_pool_are_released() {
    let Some(dev) = device() else { return };
    let (Some(old), Some(new)) = (pool(&dev), pool(&dev)) else {
        return;
    };
    let mut renderer = Renderer::new(dev.clone()).unwrap();
    let neutral = look(GradeSettings::default());
    let before = refs(&old);

    let old_frame = frame(&old);
    renderer
        .render_to_image(&old_frame, &neutral, SIZE, SIZE)
        .unwrap();
    drop(old_frame);
    assert!(refs(&old) > before, "the cache holds the texture it views");

    // The next clip plays; the old decoder is gone and only the renderer could keep its pool.
    let new_frame = frame(&new);
    for _ in 0..120 {
        renderer
            .render_to_image(&new_frame, &neutral, SIZE, SIZE)
            .unwrap();
    }
    assert!(
        format!("{renderer:?}").contains("cached_views: 1"),
        "{renderer:?}"
    );
    assert_eq!(refs(&old), before, "the old pool is no longer pinned");
}

#[test]
fn a_sink_that_drops_its_frame_lets_the_pool_go_at_once() {
    use fc_playback::VideoSink as _;
    let Some(dev) = device() else { return };
    let Some(texture) = pool(&dev) else { return };
    let sink = OffscreenSink::new(dev.clone(), (SIZE, SIZE)).unwrap();
    let before = refs(&texture);
    show(&sink, &texture);
    assert_eq!(sink.cached_decoder_views(), 1);
    assert!(
        refs(&texture) > before,
        "the cache holds the texture it views"
    );
    // The timeline closes (or a gap): no frame held, so nothing pins the decoder's pool once
    // the GPU is done with the draw, with no further draws needed.
    sink.show_gap().unwrap();
    assert_eq!(sink.cached_decoder_views(), 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    while refs(&texture) != before {
        assert!(Instant::now() < deadline, "the pool is still pinned");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(dev.frames_held(), 0);
}

#[test]
fn a_new_lut_replaces_the_cached_one() {
    let Some(dev) = device() else { return };
    let Some(texture) = pool(&dev) else { return };
    let mut renderer = Renderer::new(dev).unwrap();
    let f = frame(&texture);
    let graded = |rgb: [f64; 3]| {
        let lut = Arc::new(Lut3d::from_fn(17, move |_| rgb).unwrap());
        look(GradeSettings {
            lut: Some(LutSetup {
                lut,
                strength: 1.0,
                input: LutInput::Display,
            }),
            ..Default::default()
        })
    };
    let centre = |image: &fc_gpu_d3d11::RgbaImage| {
        let i = ((SIZE / 2 * SIZE + SIZE / 2) * 4) as usize;
        [image.pixels[i], image.pixels[i + 1], image.pixels[i + 2]]
    };
    // Each LUT is dropped before the next is made, so the allocator may hand the next one
    // the same address: the cache must still notice the change.
    for (rgb, expect) in [
        ([1.0, 0.0, 0.0], 0),
        ([0.0, 0.0, 1.0], 2),
        ([0.0, 1.0, 0.0], 1),
    ] {
        let image = renderer
            .render_to_image(&f, &graded(rgb), SIZE, SIZE)
            .unwrap();
        let px = centre(&image);
        assert!(
            px[expect] > 200 && px.iter().filter(|&&v| v > 50).count() == 1,
            "{rgb:?} -> {px:?}"
        );
    }
}

#[test]
fn textures_of_another_device_are_refused_gpu() {
    // Two devices on the same adapter, as when a decoder opens its own instead of the
    // renderer's: drawing the other's texture must fail cleanly, never reach the driver.
    let (Some(renderer_device), Some(decoder_device)) = (device(), device()) else {
        return;
    };
    let Some(texture) = pool(&decoder_device) else {
        return;
    };
    let foreign = frame(&texture);
    let mut renderer = Renderer::new(renderer_device).unwrap();
    let err = renderer
        .render_to_image(&foreign, &look(GradeSettings::default()), SIZE, SIZE)
        .unwrap_err();
    assert!(
        err.to_string().contains("another Direct3D 11 device"),
        "{err}"
    );
    assert_eq!(renderer.cached_decoder_views(), 0);

    // The same texture on its own device draws.
    let mut own = Renderer::new(decoder_device).unwrap();
    own.render_to_image(&foreign, &look(GradeSettings::default()), SIZE, SIZE)
        .unwrap();
    assert_eq!(own.cached_decoder_views(), 1);
}
