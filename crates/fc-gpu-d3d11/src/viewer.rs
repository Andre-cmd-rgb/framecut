//! The viewer: a child window with its own flip-model swap chain.
//!
//! The app places it over its viewer area. Video presents here at the source cadence while
//! the UI redraws only when something in it changes, so neither waits on the other. Nothing
//! presents while paused unless the picture or grade changes.

use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use fc_media::VideoFrame;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FRAME_STATISTICS, DXGI_MWA_FLAGS, DXGI_MWA_NO_ALT_ENTER, DXGI_MWA_NO_WINDOW_CHANGES,
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowThreadProcessId, HTTRANSPARENT,
    PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
    ShowWindow, WM_CLOSE, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_CHILD,
    WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOPARENTNOTIFY,
};
use windows::core::{Interface, w};

use crate::D3d11Device;
use crate::assets::Assets;
use crate::composite::{prepare, sink_target};
use crate::renderer::{RenderError, RenderStats, Renderer};
use fc_playback::PreviewQuality;
use fc_playback::plan::{FramePlan, Target};
use fc_render::{OutputEncoding, RenderLook};

/// Background around the picture: the app's panel color.
const BACKGROUND: [f32; 4] = [0.06, 0.06, 0.065, 1.0];

/// Called when a sink's target changes (size, quality step) or it needs a redraw (shown
/// again): bind the retained frame again with the new target and show it.
pub(crate) type TargetListener = Arc<dyn Fn() + Send + Sync>;

/// What one `show` did, for playback traces.
#[derive(Debug, Clone, Copy)]
pub struct PresentInfo {
    pub render: RenderStats,
    /// When `Present` returned.
    pub presented_at: Instant,
    /// CPU time from the call until `Present` returned.
    pub cpu_time: Duration,
    /// Of `cpu_time`, the `Present` call itself.
    pub submit: Duration,
    /// DXGI's present counter after this present, when available.
    pub present_count: Option<u32>,
}

struct State {
    swapchain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    /// The swap chain's buffer size.
    size: (u32, u32),
    pending_size: Option<(u32, u32)>,
    /// The window's size. The buffer matches it at full quality and is smaller at reduced
    /// quality; the compositor stretches it to the window.
    window: (u32, u32),
    quality: PreviewQuality,
    renderer: Renderer,
    last: Option<(VideoFrame, RenderLook)>,
    visible: bool,
    /// The size the next present renders at: the window's at the current quality.
    wanted: (u32, u32),
    /// Counts changes of `wanted`: frame plans name the surface generation they were bound
    /// for ([`Target::surface`]).
    surface: u64,
}

/// A child window that shows video. Create it on the parent window's UI thread and call
/// `set_bounds` and `set_visible` there; `show`, `show_plan`, `regrade` and `clear` may be
/// called from any thread. It may be dropped on any thread.
pub struct Viewer {
    hwnd: isize,
    device: Arc<D3d11Device>,
    /// The renderer's LUT and title textures, for uploads ahead of time without the state lock.
    assets: Arc<Assets>,
    state: Mutex<State>,
    on_target_change: Mutex<Option<TargetListener>>,
}

// SAFETY: the HWND is only used with thread-agnostic calls (SetWindowPos, ShowWindow,
// DestroyWindow from the owner); D3D11 work is serialized by the mutex and the device's
// multithread protection.
unsafe impl Send for Viewer {}
unsafe impl Sync for Viewer {}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer")
            .field("hwnd", &format_args!("{:#x}", self.hwnd))
            .finish()
    }
}

unsafe extern "system" fn viewer_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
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
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let swapchain =
                factory.CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)?;
            // A child window never goes fullscreen; keep DXGI out of the UI thread's message
            // queue (no Alt+Enter handling, no window monitoring).
            let _ = factory.MakeWindowAssociation(
                hwnd,
                DXGI_MWA_FLAGS(DXGI_MWA_NO_ALT_ENTER.0 | DXGI_MWA_NO_WINDOW_CHANGES.0),
            );
            let renderer = Renderer::new(device.clone())?;
            Ok(Arc::new(Viewer {
                hwnd: hwnd.0 as isize,
                device,
                assets: renderer.assets.clone(),
                state: Mutex::new(State {
                    swapchain,
                    rtv: None,
                    size: (8, 8),
                    pending_size: None,
                    window: (8, 8),
                    quality: PreviewQuality::Full,
                    renderer,
                    last: None,
                    visible: false,
                    wanted: (8, 8),
                    surface: 0,
                }),
                on_target_change: Mutex::new(None),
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
            let _ = SetWindowPos(
                self.hwnd(),
                None,
                x,
                y,
                w as i32,
                h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        let mut s = self.lock();
        s.window = (w, h);
        let pending = Self::resize_for(&mut s);
        let changed = Self::publish_surface(&mut s);
        if pending && s.visible && s.last.is_some() {
            let _ = Self::render_last(&mut s);
        }
        drop(s);
        if changed {
            self.notify_target_change();
        }
    }

    /// Asks for the buffer size the window and quality call for. Replaces any size still
    /// pending, including with "no change" when it went back to the current size before the
    /// next present. Returns whether a resize is pending.
    fn resize_for(s: &mut State) -> bool {
        let want = s.quality.render_size(s.window);
        s.pending_size = (s.size != want).then_some(want);
        s.pending_size.is_some()
    }

    /// Advances the surface generation if the size frames render at changed. Returns whether
    /// it did.
    fn publish_surface(s: &mut State) -> bool {
        let want = s.quality.render_size(s.window);
        if want == s.wanted {
            return false;
        }
        s.wanted = want;
        s.surface += 1;
        true
    }

    /// Renders the frames that follow at `quality` (see [`PreviewQuality`]); with `redraw`,
    /// presents the current picture again at once. Reduced, the swap chain's buffer shrinks
    /// and the compositor scales it to the window, which costs nothing here.
    pub fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) {
        let mut s = self.lock();
        s.quality = quality;
        let pending = Self::resize_for(&mut s);
        let changed = Self::publish_surface(&mut s);
        if pending && redraw && s.visible && s.last.is_some() {
            let _ = Self::render_last(&mut s);
        }
        drop(s);
        if changed {
            self.notify_target_change();
        }
    }

    pub fn set_visible(&self, visible: bool) {
        // SAFETY: showing or hiding our own child window without activating it.
        unsafe {
            let _ = ShowWindow(self.hwnd(), if visible { SW_SHOWNA } else { SW_HIDE });
        }
        let mut s = self.lock();
        let shown = visible && !s.visible;
        s.visible = visible;
        if visible && s.last.is_some() {
            let _ = Self::render_last(&mut s);
        }
        drop(s);
        if shown {
            self.notify_target_change();
        }
    }

    /// Calls `listener` (outside the viewer's locks, on the thread that made the change) when
    /// the target frame plans are bound for changes, or the viewer is shown again: the engine
    /// then binds its retained frame with [`Viewer::target`] and shows it. Replaces any
    /// listener set before.
    pub fn set_on_target_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self
            .on_target_change
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(listener));
    }

    fn notify_target_change(&self) {
        let listener = self
            .on_target_change
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// What frame plans for this viewer are bound for: the size the next present renders at
    /// (the window's, smaller at reduced quality), `output` with 8-bit dither, the
    /// background as the matte around fitted files, this device and the surface generation.
    pub fn target(&self, output: OutputEncoding) -> Target {
        let s = self.lock();
        sink_target(&self.device, s.wanted, output, BACKGROUND, s.surface)
    }

    /// Uploads the titles and LUTs `plan` draws, starts compiling the compositing shaders if
    /// it may need them and hands decoders' queued work to the GPU. For the decode thread,
    /// well before [`Viewer::show_plan`]; takes no lock `show_plan` holds while drawing.
    pub fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        if plan.target.device != self.device.id() {
            return Err(RenderError::TargetChanged);
        }
        prepare(&self.device, &self.assets, plan)
    }

    /// Draws `plan` and presents it at the next vertical blank. A plan without layers shows
    /// the background (a gap). Fails with [`RenderError::TargetChanged`], presenting nothing
    /// and keeping the current picture, when the plan was bound for another size, surface
    /// generation or device than [`Viewer::target`] gives now.
    ///
    /// The viewer keeps no reference to the plan: the engine retains its frame for redraws
    /// ([`Viewer::set_on_target_change`] says when one is needed).
    pub fn show_plan(&self, plan: &FramePlan<'_>) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut s = self.lock();
        let t = &plan.target;
        if (t.width, t.height) != s.wanted || t.surface != s.surface || t.device != self.device.id()
        {
            return Err(RenderError::TargetChanged);
        }
        // A frame shown the old way is no longer what the viewer holds.
        s.last = None;
        Self::prepare_target(&mut s)?;
        let rtv = s.rtv.clone().expect("rtv");
        let render = s.renderer.draw_plan(plan, &rtv, BACKGROUND)?;
        let submitting = Instant::now();
        // SAFETY: presenting our swap chain with vsync.
        if let Err(e) = unsafe { s.swapchain.Present(1, DXGI_PRESENT(0)).ok() } {
            return Err(s.renderer.on_error(e.into()));
        }
        let submit = submitting.elapsed();
        let present_count = unsafe { s.swapchain.GetLastPresentCount() }.ok();
        Ok(PresentInfo {
            render,
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit,
            present_count,
        })
    }

    /// Releases every GPU resource the viewer's renderer holds (see [`Renderer::release_all`])
    /// and the frame it holds.
    pub fn release_all(&self) {
        let mut s = self.lock();
        s.last = None;
        s.renderer.release_all();
    }

    /// Draws `frame` and presents it at the next vertical blank.
    pub fn show(&self, frame: VideoFrame, look: RenderLook) -> Result<PresentInfo, RenderError> {
        let mut s = self.lock();
        s.last = Some((frame, look));
        Self::render_last(&mut s)
    }

    /// Re-presents the current frame with a new look, for grading while paused. While playing,
    /// give the look to the engine instead: a regrade presents an extra frame between the
    /// engine's, off the source cadence.
    pub fn regrade(&self, look: RenderLook) -> Result<Option<PresentInfo>, RenderError> {
        let mut s = self.lock();
        let Some(last) = s.last.as_mut() else {
            return Ok(None);
        };
        last.1 = look;
        Self::render_last(&mut s).map(Some)
    }

    /// Shows only the background (a gap in the timeline) and drops the held frame, and the
    /// views that keep decoder surfaces alive.
    pub fn clear(&self) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut s = self.lock();
        s.last = None;
        s.renderer.release_decoder_views();
        Self::prepare_target(&mut s)?;
        let rtv = s.rtv.clone().expect("rtv");
        // SAFETY: clearing our back buffer and presenting with vsync.
        let submitting;
        unsafe {
            s.renderer
                .device()
                .context
                .ClearRenderTargetView(&rtv, &BACKGROUND);
            submitting = Instant::now();
            s.swapchain.Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(PresentInfo {
            render: RenderStats::default(),
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit: submitting.elapsed(),
            present_count: None,
        })
    }

    pub fn device(&self) -> &Arc<D3d11Device> {
        &self.device
    }

    /// Drops the held frame so its decoder surface can be reused, and the cached views that
    /// would keep closed decoders' surfaces alive.
    pub fn release_frame(&self) {
        let mut s = self.lock();
        s.last = None;
        s.renderer.release_decoder_views();
    }

    /// Present statistics from DXGI: present count, refresh count and the QPC time of the
    /// last vertical blank. Fails while the window is not on screen.
    pub fn frame_statistics(&self) -> Option<(u32, u32, i64)> {
        let s = self.lock();
        let mut stats = DXGI_FRAME_STATISTICS::default();
        // SAFETY: plain out-parameter call.
        unsafe { s.swapchain.GetFrameStatistics(&mut stats) }.ok()?;
        Some((
            stats.PresentCount,
            stats.PresentRefreshCount,
            stats.SyncQPCTime,
        ))
    }

    fn prepare_target(s: &mut State) -> Result<(), RenderError> {
        if let Some(size) = s.pending_size.take() {
            s.rtv = None;
            // SAFETY: the only back buffer reference (the RTV) was released above and draws
            // unbind it. Flushing runs Direct3D 11's deferred destruction of that view, without
            // which ResizeBuffers can fail.
            unsafe {
                s.renderer.device().context.Flush();
                s.swapchain.ResizeBuffers(
                    0,
                    size.0,
                    size.1,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
            }
            s.size = size;
        }
        if s.rtv.is_none() {
            // SAFETY: back buffer 0 of a flip-model swap chain; one RTV for it.
            unsafe {
                let back: ID3D11Texture2D = s.swapchain.GetBuffer(0)?;
                let mut rtv = None;
                s.renderer
                    .device()
                    .device
                    .CreateRenderTargetView(&back, None, Some(&mut rtv))?;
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
        let render = s
            .renderer
            .draw(&frame, &look, &rtv, s.size, Some(8), BACKGROUND)?;
        let submitting = Instant::now();
        // SAFETY: presenting our swap chain with vsync.
        unsafe { s.swapchain.Present(1, DXGI_PRESENT(0)).ok()? };
        let submit = submitting.elapsed();
        let present_count = unsafe { s.swapchain.GetLastPresentCount() }.ok();
        Ok(PresentInfo {
            render,
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit,
            present_count,
        })
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // The last reference often goes on a playback or regrade thread, where DestroyWindow
        // fails (only the creating thread may destroy a window) and the child, possibly still
        // visible with its last picture, would stay over the UI. There, ask the owner thread
        // to close it: WM_CLOSE's default handling destroys the window. Posting never blocks.
        // SAFETY: our own window; both calls are allowed from any thread.
        unsafe {
            let owner = GetWindowThreadProcessId(self.hwnd(), None);
            if owner == GetCurrentThreadId() {
                let _ = DestroyWindow(self.hwnd());
            } else if owner != 0 {
                let _ = PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl fc_playback::VideoSink for Viewer {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(Viewer::device(self).clone())
    }

    fn target(&self, output: OutputEncoding) -> Target {
        Viewer::target(self, output)
    }

    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), fc_playback::SinkError> {
        Viewer::prepare_plan(self, plan).map_err(Into::into)
    }

    fn show_plan(
        &self,
        plan: &FramePlan<'_>,
    ) -> Result<fc_playback::SinkPresent, fc_playback::SinkError> {
        Ok(Viewer::show_plan(self, plan)?.into())
    }

    fn show_gap(&self) -> Result<fc_playback::SinkPresent, fc_playback::SinkError> {
        let info = self.clear()?;
        self.release_all();
        Ok(info.into())
    }

    fn set_preview_quality(&self, quality: PreviewQuality, _: bool) -> bool {
        // The engine redraws: the viewer holds no frame of a plan.
        Viewer::set_preview_quality(self, quality, false);
        true
    }

    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.set_on_target_change(move || listener());
    }
}

impl From<PresentInfo> for fc_playback::SinkPresent {
    fn from(p: PresentInfo) -> Self {
        fc_playback::SinkPresent {
            cpu_time: p.cpu_time,
            zero_copy: p.render.zero_copy,
            lock_wait: p.render.lock_wait,
            submit: p.submit,
        }
    }
}

impl From<RenderError> for fc_playback::SinkError {
    fn from(e: RenderError) -> Self {
        match &e {
            RenderError::TargetChanged => fc_playback::SinkError::TargetChanged,
            RenderError::DeviceLost(_) => fc_playback::SinkError::DeviceLost(e.to_string()),
            _ => fc_playback::SinkError::Failed(e.to_string()),
        }
    }
}
