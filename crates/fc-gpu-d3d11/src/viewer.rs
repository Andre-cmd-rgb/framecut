//! The viewer: a child window with its own flip-model swap chain.
//!
//! The app places it over its viewer area. Video presents here at the source cadence while
//! the UI redraws only when something in it changes, so neither waits on the other. Nothing
//! presents while paused unless the picture or grade changes.

use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use fc_media::VideoFrame;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FRAME_STATISTICS, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, RegisterClassExW, SW_HIDE, SW_SHOWNA,
    SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, ShowWindow, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW,
    WS_CHILD, WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOPARENTNOTIFY,
};
use windows::core::{Interface, w};

use crate::renderer::{RenderError, RenderStats, Renderer};
use fc_render::RenderLook;
use crate::D3d11Device;

/// Background around the picture: the app's panel color.
const BACKGROUND: [f32; 4] = [0.06, 0.06, 0.065, 1.0];

/// What one `show` did, for playback traces.
#[derive(Debug, Clone, Copy)]
pub struct PresentInfo {
    pub render: RenderStats,
    /// When `Present` returned.
    pub presented_at: Instant,
    /// CPU time from the call until `Present` returned.
    pub cpu_time: Duration,
    /// DXGI's present counter after this present, when available.
    pub present_count: Option<u32>,
}

struct State {
    swapchain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    pending_size: Option<(u32, u32)>,
    renderer: Renderer,
    last: Option<(VideoFrame, RenderLook)>,
    visible: bool,
}

/// A child window that shows video. Create it on the parent window's UI thread; `show` and
/// `redraw` may be called from any thread.
pub struct Viewer {
    hwnd: isize,
    device: Arc<D3d11Device>,
    state: Mutex<State>,
}

// SAFETY: the HWND is only used with thread-agnostic calls (SetWindowPos, ShowWindow,
// DestroyWindow from the owner); D3D11 work is serialized by the mutex and the device's
// multithread protection.
unsafe impl Send for Viewer {}
unsafe impl Sync for Viewer {}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer").field("hwnd", &format_args!("{:#x}", self.hwnd)).finish()
    }
}

unsafe extern "system" fn viewer_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // Mouse input goes to the app underneath (same thread), so the viewer area keeps
        // working as part of the UI.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // The swap chain holds the picture; nothing to paint.
            // SAFETY: validating our own window.
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn register_class() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: registering a window class with a static name and procedure.
        unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(viewer_proc),
                hInstance: instance.into(),
                lpszClassName: w!("FramecutViewer"),
                ..Default::default()
            };
            RegisterClassExW(&class);
        }
    });
}

impl Viewer {
    /// Creates the viewer as a hidden child of `parent` (an `HWND` as an integer).
    pub fn new(device: Arc<D3d11Device>, parent: isize) -> Result<Arc<Viewer>, RenderError> {
        register_class();
        // SAFETY: creating a child window of a live parent on the parent's thread, then a swap
        // chain for it on our device.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let hwnd = CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                w!("FramecutViewer"),
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                8,
                8,
                Some(HWND(parent as *mut _)),
                None,
                Some(instance.into()),
                None,
            )?;
            let dxgi_device: IDXGIDevice = device.device.cast()?;
            let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 8,
                Height: 8,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let swapchain = factory.CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)?;
            let renderer = Renderer::new(device.clone())?;
            Ok(Arc::new(Viewer {
                hwnd: hwnd.0 as isize,
                device,
                state: Mutex::new(State {
                    swapchain,
                    rtv: None,
                    size: (8, 8),
                    pending_size: None,
                    renderer,
                    last: None,
                    visible: false,
                }),
            }))
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Places the viewer in physical pixels relative to the parent's client area. Re-presents
    /// the current picture at the new size. Call only when the bounds change.
    pub fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
        let (w, h) = (width.max(1), height.max(1));
        // SAFETY: moving our own child window.
        unsafe {
            let _ = SetWindowPos(self.hwnd(), None, x, y, w as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        let mut s = self.lock();
        if s.size != (w, h) {
            s.pending_size = Some((w, h));
            if s.visible && s.last.is_some() {
                let _ = Self::render_last(&mut s);
            }
        }
    }

    pub fn set_visible(&self, visible: bool) {
        // SAFETY: showing or hiding our own child window without activating it.
        unsafe {
            let _ = ShowWindow(self.hwnd(), if visible { SW_SHOWNA } else { SW_HIDE });
        }
        let mut s = self.lock();
        s.visible = visible;
        if visible && s.last.is_some() {
            let _ = Self::render_last(&mut s);
        }
    }

    /// Draws `frame` and presents it at the next vertical blank.
    pub fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<PresentInfo, RenderError> {
        let mut s = self.lock();
        s.last = Some((frame, look));
        Self::render_last(&mut s)
    }

    /// Re-presents the current frame with a new look, for grading while paused.
    pub fn regrade(&self, look: RenderLook) -> Result<Option<PresentInfo>, RenderError> {
        let mut s = self.lock();
        let Some(last) = s.last.as_mut() else { return Ok(None) };
        last.1 = look;
        Self::render_last(&mut s).map(Some)
    }

    /// Shows only the background (a gap in the timeline) and drops the held frame.
    pub fn clear(&self) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut s = self.lock();
        s.last = None;
        Self::prepare_target(&mut s)?;
        let rtv = s.rtv.clone().expect("rtv");
        // SAFETY: clearing our back buffer and presenting with vsync.
        unsafe {
            s.renderer.device().context.ClearRenderTargetView(&rtv, &BACKGROUND);
            s.swapchain.Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(PresentInfo { render: RenderStats::default(), presented_at: Instant::now(), cpu_time: start.elapsed(), present_count: None })
    }

    pub fn device(&self) -> &Arc<D3d11Device> {
        &self.device
    }

    /// Drops the held frame so its decoder surface can be reused.
    pub fn release_frame(&self) {
        self.lock().last = None;
    }

    /// Present statistics from DXGI: present count, refresh count and the QPC time of the
    /// last vertical blank. Fails while the window is not on screen.
    pub fn frame_statistics(&self) -> Option<(u32, u32, i64)> {
        let s = self.lock();
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: plain out-parameter call.
        unsafe { s.swapchain.GetFrameStatistics(&mut stats) }.ok()?;
        Some((stats.PresentCount, stats.PresentRefreshCount, stats.SyncQPCTime))
    }

    fn prepare_target(s: &mut State) -> Result<(), RenderError> {
        if let Some(size) = s.pending_size.take() {
            s.rtv = None;
            // SAFETY: all back buffer references (the RTV) were released above.
            unsafe { s.swapchain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))? };
            s.size = size;
        }
        if s.rtv.is_none() {
            // SAFETY: back buffer 0 of a flip-model swap chain; one RTV for it.
            unsafe {
                let back: ID3D11Texture2D = s.swapchain.GetBuffer(0)?;
                let mut rtv = None;
                s.renderer.device().device.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
                s.rtv = rtv;
            }
        }
        Ok(())
    }

    fn render_last(s: &mut State) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        Self::prepare_target(s)?;
        let rtv = s.rtv.clone().expect("rtv");
        let (frame, look) = s.last.as_ref().expect("frame to render");
        let (frame, look) = (frame.clone(), look.clone());
        let render = s.renderer.draw(&frame, &look, &rtv, s.size, Some(8), BACKGROUND)?;
        // SAFETY: presenting our swap chain with vsync.
        unsafe { s.swapchain.Present(1, DXGI_PRESENT(0)).ok()? };
        let present_count = unsafe { s.swapchain.GetLastPresentCount() }.ok();
        Ok(PresentInfo { render, presented_at: Instant::now(), cpu_time: start.elapsed(), present_count })
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // SAFETY: destroying our own window. Must run on the creating thread to succeed; if
        // not, the window goes away with its parent.
        unsafe {
            let _ = DestroyWindow(self.hwnd());
        }
    }
}

#[allow(dead_code)]
fn client_rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    // SAFETY: plain out-parameter call.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut r);
    }
    r
}

impl fc_playback::VideoSink for Viewer {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(self.device.clone())
    }

    fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<fc_playback::SinkPresent, String> {
        Viewer::show(self, frame, look)
            .map(|p| fc_playback::SinkPresent { cpu_time: p.cpu_time, zero_copy: p.render.zero_copy })
            .map_err(|e| e.to_string())
    }

    fn show_gap(&self) -> Result<fc_playback::SinkPresent, String> {
        self.clear()
            .map(|p| fc_playback::SinkPresent { cpu_time: p.cpu_time, zero_copy: false })
            .map_err(|e| e.to_string())
    }
}
