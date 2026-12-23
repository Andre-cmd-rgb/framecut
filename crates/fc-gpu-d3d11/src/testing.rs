//! What the crate's unit tests share: a WARP device, small frames and a hidden parent window.

use std::fmt::Display;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use fc_color::{BitDepth, ProfileRegistry, Range, YuvMatrix};
use fc_core::{FrameRate, Time};
use fc_media::{
    ChromaSubsampling, ColorTags, CpuPlanes, FrameData, GpuApi, GpuSurface, NativeTexture,
    PixelLayout, Rect, VideoFrame,
};
use fc_playback::plan::{Evaluator, FramePlan, LookTable, Program, Target, TitleBindings, bind};
use fc_render::{ColorSetup, GradeSettings, OutputEncoding, PixelRect, RenderLook};
use fc_timeline::{Edit, Generator, Placement, Project, Sequence, TrackKind};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, ID3D11RenderTargetView, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    TranslateMessage, WINDOW_EX_STYLE, WS_OVERLAPPED,
};
use windows::core::{Interface, w};

use crate::renderer::read_staging;
use crate::{D3d11Device, RgbaImage};

/// How long a test waits for something that should take milliseconds, on a busy machine.
pub(crate) const PATIENCE: Duration = Duration::from_secs(20);

/// A WARP device, or `None` with a note. With `FRAMECUT_REQUIRE_D3D11=1` (CI's Windows
/// jobs) a missing device fails the test instead, as in the integration tests.
pub(crate) fn warp() -> Option<Arc<D3d11Device>> {
    opened(D3d11Device::warp())
}

/// [`warp`], passing for a graphics card.
pub(crate) fn warp_as_a_card() -> Option<Arc<D3d11Device>> {
    opened(D3d11Device::warp_named("a graphics card", false))
}

fn opened(made: windows::core::Result<Arc<D3d11Device>>) -> Option<Arc<D3d11Device>> {
    match made {
        Ok(d) => Some(d),
        Err(e) => {
            assert!(
                std::env::var_os("FRAMECUT_REQUIRE_D3D11").is_none_or(|v| v != "1"),
                "FRAMECUT_REQUIRE_D3D11=1, but there is no WARP device: {e}"
            );
            skipped(format_args!("the whole test: no WARP device ({e})"));
            None
        }
    }
}

/// Says what this test didn't check. CI shows it for passing tests too.
pub(crate) fn skipped(what: impl Display) {
    let test = std::thread::current();
    eprintln!("SKIPPED in {}: {what}", test.name().unwrap_or("?"));
}

pub(crate) fn look() -> RenderLook {
    let profile = ProfileRegistry::with_builtins()
        .get("apple-log")
        .unwrap()
        .clone();
    RenderLook {
        color: ColorSetup::from_profile(
            &profile,
            Some(YuvMatrix::Bt709),
            Some(Range::Limited),
            BitDepth::EIGHT,
        ),
        grade: GradeSettings::default(),
        rotation: 0,
        pixel_aspect: (1, 1),
        output: OutputEncoding::Rec709,
    }
}

/// Binds a frame of one solid color for `target` and gives it to `show`.
pub(crate) fn solid<R>(target: Target, show: impl FnOnce(&FramePlan<'_>) -> R) -> R {
    colored(BLUE, target, show)
}

/// [`solid`] in `color`.
pub(crate) fn colored<R>(
    color: [f64; 3],
    target: Target,
    show: impl FnOnce(&FramePlan<'_>) -> R,
) -> R {
    let program = Program::compile(Arc::new(colors_timeline(&[color])), None);
    let mut slot = program.slot();
    Evaluator::new(&program).evaluate_into(0, 1, &mut slot);
    let (looks, titles) = (LookTable::default(), TitleBindings::empty());
    show(&bind(&slot, &looks, &titles, target))
}

const BLUE: [f64; 3] = [0.2, 0.4, 0.6];

/// `halves` at their `places` on `background`, as an image of `size`.
pub(crate) fn side_by_side_on(
    background: [f32; 4],
    size: (u32, u32),
    places: [PixelRect; 2],
    halves: [Option<&RgbaImage>; 2],
) -> RgbaImage {
    let fill = background.map(|c| (c * 255.0).round() as u8);
    let mut image = RgbaImage {
        width: size.0,
        height: size.1,
        pixels: fill.repeat(size.0 as usize * size.1 as usize),
    };
    for (place, half) in places.iter().zip(halves) {
        let Some(half) = half else { continue };
        assert_eq!((half.width, half.height), (place.width, place.height));
        let row = place.width as usize * 4;
        for y in 0..place.height as usize {
            let at = ((place.y as usize + y) * size.0 as usize + place.x as usize) * 4;
            image.pixels[at..at + row].copy_from_slice(&half.pixels[y * row..(y + 1) * row]);
        }
    }
    image
}

/// A thousand seconds of one color, at 24 fps.
pub(crate) fn solid_timeline() -> Sequence {
    colors_timeline(&[BLUE])
}

/// A thousand seconds of each of `colors`, one after the other, at 24 fps.
pub(crate) fn colors_timeline(colors: &[[f64; 3]]) -> Sequence {
    let mut p = Project::new();
    p.add_sequence("t", FrameRate::FPS_24);
    let add = Edit::AddTrack {
        kind: TrackKind::Video,
        index: None,
    };
    let track = p.apply(0, add).unwrap().track.unwrap();
    for color in colors {
        let color = Edit::PlaceGenerator {
            tracks: vec![track],
            placement: Placement::Append,
            generator: Generator::solid_color(*color),
            duration: Time::from_secs_int(1000),
        };
        p.apply(0, color).unwrap();
    }
    p.sequence(0).unwrap().clone()
}

/// The side of [`texture`]s.
pub(crate) const SIZE: u32 = 64;

/// An 8-bit 4:2:0 frame of `size` x `size` in `data`, NV12.
pub(crate) fn nv12_frame(size: u32, data: FrameData) -> VideoFrame {
    VideoFrame {
        stream: 0,
        pts: Time::ZERO,
        duration: None,
        width: size,
        height: size,
        visible: Rect {
            x: 0,
            y: 0,
            width: size,
            height: size,
        },
        layout: PixelLayout {
            format: "nv12".into(),
            bit_depth: 8,
            chroma: ChromaSubsampling::Cs420,
            planar: true,
            alpha: false,
        },
        color: ColorTags::UNKNOWN,
        data,
    }
}

/// Mid gray in CPU memory.
#[derive(Debug)]
struct Gray {
    size: u32,
    bytes: Vec<u8>,
}

impl CpuPlanes for Gray {
    fn plane_count(&self) -> usize {
        2
    }
    fn plane(&self, index: usize) -> &[u8] {
        let luma = (self.size * self.size) as usize;
        &self.bytes[..luma >> index]
    }
    fn stride(&self, _index: usize) -> usize {
        self.size as usize
    }
}

pub(crate) fn cpu_frame(size: u32) -> VideoFrame {
    let bytes = vec![128; (size * size) as usize];
    nv12_frame(size, FrameData::Cpu(Arc::new(Gray { size, bytes })))
}

/// A slice of a texture array, like a decoder's surface.
#[derive(Debug)]
pub(crate) struct Surface(pub ID3D11Texture2D, pub u32);

// SAFETY: Direct3D 11 resources are free-threaded.
unsafe impl Send for Surface {}
unsafe impl Sync for Surface {}

// SAFETY: `native` is the texture this surface holds a reference to.
unsafe impl GpuSurface for Surface {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn native(&self) -> NativeTexture {
        NativeTexture {
            handle: self.0.as_raw(),
            slice: self.1,
        }
    }
}

/// A two-slice texture array like a decoder's pool, when the device has `format`.
pub(crate) fn texture(dev: &D3d11Device, format: DXGI_FORMAT) -> Option<ID3D11Texture2D> {
    texture_bound(dev, format, D3D11_BIND_SHADER_RESOURCE.0 as u32)
}

/// [`texture`] with other bind flags.
pub(crate) fn texture_bound(
    dev: &D3d11Device,
    format: DXGI_FORMAT,
    bind: u32,
) -> Option<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: SIZE,
        Height: SIZE,
        MipLevels: 1,
        ArraySize: 2,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid descriptor, no initial data.
    unsafe { dev.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .ok()
        .and(tex)
}

/// The RGBA8 picture in `target`, read back.
pub(crate) fn read_target(dev: &D3d11Device, target: &ID3D11RenderTargetView) -> RgbaImage {
    // SAFETY: a copy of the target's texture into a CPU-readable one of the same shape, whose
    // rows are read within the mapped pitch.
    unsafe {
        let texture: ID3D11Texture2D = target.GetResource().unwrap().cast().unwrap();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..desc
        };
        let mut staging = None;
        (dev.device)
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .unwrap();
        let staging = staging.unwrap();
        let _context = dev.lock_context();
        dev.context.CopyResource(&staging, &texture);
        let row_bytes = desc.Width as usize * 4;
        let mut pixels = vec![0; row_bytes * desc.Height as usize];
        read_staging(&dev.context, &staging, &mut pixels, row_bytes).unwrap();
        RgbaImage {
            width: desc.Width,
            height: desc.Height,
            pixels,
        }
    }
}

/// A decoder surface without a texture, that says when it is let go.
#[derive(Debug)]
pub(crate) struct Tracked(pub std::sync::mpsc::Sender<()>);

impl Drop for Tracked {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

// SAFETY: a null handle, which importers refuse.
unsafe impl GpuSurface for Tracked {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn native(&self) -> NativeTexture {
        NativeTexture {
            handle: std::ptr::null_mut(),
            slice: 0,
        }
    }
}

/// A window that is never shown, for the viewer to be a child of. Belongs to the thread that
/// made it, which must pump messages while other threads work on the child.
pub(crate) struct HiddenWindow(pub HWND);

impl HiddenWindow {
    pub(crate) fn new() -> HiddenWindow {
        // SAFETY: a plain window of a system class, without WS_VISIBLE.
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("framecut test"),
                WS_OVERLAPPED,
                0,
                0,
                320,
                240,
                None,
                None,
                None,
                None,
            )
        };
        HiddenWindow(hwnd.expect("a hidden window"))
    }

    pub(crate) fn id(&self) -> isize {
        self.0.0 as isize
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: our own window, on its thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Handles this thread's window messages.
pub(crate) fn pump() {
    let mut msg = MSG::default();
    // SAFETY: the standard message loop, without waiting.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Pumps messages until `rx` has a message; panics with `what` after [`PATIENCE`].
pub(crate) fn wait_for<T>(rx: &Receiver<T>, what: &str) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        pump();
        match rx.recv_timeout(Duration::from_millis(5)) {
            Ok(v) => return v,
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(e) => panic!("{what}: {e}"),
        }
    }
}

/// Pumps messages until `done`; panics with `what` after [`PATIENCE`].
pub(crate) fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        pump();
        std::thread::sleep(Duration::from_millis(2));
    }
}
