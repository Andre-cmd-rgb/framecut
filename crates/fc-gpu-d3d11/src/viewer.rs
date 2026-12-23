//! The viewer: a child window with its own flip-model swap chain.
//!
//! The app places it over its viewer area. Video presents here at the source cadence while
//! the UI redraws only when something in it changes, so neither waits on the other. Nothing
//! presents while paused unless the picture or grade changes.
//!
//! # Threads
//!
//! Presenting waits for the display, so the UI thread never presents and never waits for a
//! thread that does. Two locks keep that true:
//!
//! - `Wanted` is what the viewer should look like (size, quality, visibility, the device
//!   generation). The UI thread changes it, held for a few instructions and never across a
//!   device, DXGI or window call.
//! - `Presenter` owns the swap chain and the renderer. Whoever draws holds it, also while
//!   `Present` waits: the engine's present thread and the viewer's own thread
//!   (`framecut-viewer`). It is taken before `Wanted`, never after it.
//!
//! The viewer holds no picture: whoever binds frame plans retains theirs and shows it again
//! when asked ([`Viewer::set_on_target_change`]). Only the background, for a gap, is the
//! viewer's own to draw again.
//!
//! The viewer's own thread sleeps until something is asked of it. It draws a gap again after a
//! resize or when the viewer is shown, once for however many requests came in meanwhile, and
//! it repairs what failed: a swap chain that wouldn't resize, a lost device. Nothing joins it.
//! It ends once the viewer is dropped, after the draw it may be in; the window is gone by
//! then, which Direct3D reports as an error, not a crash.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, Weak};
use std::time::{Duration, Instant};

use fc_media::DeviceLossKind;
use fc_playback::PreviewQuality;
use fc_playback::plan::{FramePlan, Target};
use fc_render::{OutputEncoding, PixelRect, VIEWER_BACKGROUND, ViewerGuides, side_by_side};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_MWA_FLAGS, DXGI_MWA_NO_ALT_ENTER,
    DXGI_MWA_NO_WINDOW_CHANGES, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindowThreadProcessId, HTTRANSPARENT,
    PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos,
    ShowWindow, WM_CLOSE, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSEXW, WS_CHILD,
    WS_CLIPSIBLINGS, WS_DISABLED, WS_EX_NOPARENTNOTIFY,
};
use windows::core::{Interface, w};

use crate::D3d11Device;
use crate::composite::sink_target;
use crate::renderer::{RenderError, RenderStats, Renderer};
use crate::sink::{Gpu, TargetListener};

/// Between two pictures side by side, in pixels at 96 DPI.
const GUTTER: u32 = 8;

/// The size of the window and swap chain until the first `set_bounds`.
const INITIAL_SIZE: (u32, u32) = (8, 8);

/// How long to wait after the first repair before the next one; doubles up to
/// [`REPAIR_PAUSE_MAX`]. A driver update takes some seconds.
const REPAIR_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 500 });
const REPAIR_PAUSE_MAX: Duration = REPAIR_PAUSE.saturating_mul(16);
/// How long a device that replaced a lost one must have been in use before it is replaced in
/// turn because the GPU hung: what is drawn or decoded may be what hangs it, and Windows
/// stops the whole machine at more than five hangs in a minute.
const HANG_PAUSE: Duration = REPAIR_PAUSE.saturating_mul(40);
/// Repairs tried in a row on a device that works. After that only a new draw asks for
/// another. A lost device is replaced however long that takes: nobody draws on it, so nobody
/// would ask.
const REPAIR_ATTEMPTS: u32 = 6;
/// Attempts to replace a lost graphics card's device before one on Windows' software renderer
/// will do: some 40 seconds.
const SOFTWARE_AFTER: u32 = 8;
/// A viewer that did without repairs this long has recovered, and the next one is the first
/// in a row again. (A present that succeeds says little: the GPU may yet hang on it.)
const RECOVERED_AFTER: Duration = Duration::from_secs(60);

/// What one [`Viewer::show_plan`] did, for playback traces.
#[derive(Debug, Clone, Copy)]
pub struct PresentInfo {
    pub render: RenderStats,
    /// When `Present` returned.
    pub presented_at: Instant,
    /// CPU time from the call until `Present` returned.
    pub cpu_time: Duration,
    /// Of `cpu_time`, the `Present` call itself.
    pub submit: Duration,
    /// DXGI's present counter after this present, when available. `None` also when nothing
    /// was presented because the viewer is hidden.
    pub present_count: Option<u32>,
}

/// What the viewer should look like now, and what its thread is asked to do.
struct Wanted {
    gpu: Gpu,
    /// The window's size. The buffer matches it at full quality and is smaller at reduced
    /// quality; the compositor stretches it to the window.
    window: (u32, u32),
    quality: PreviewQuality,
    /// The size frames render at: the window's at the current quality.
    size: (u32, u32),
    /// Counts changes of `size` and `gpu`: frame plans name the surface generation they were
    /// bound for ([`Target::surface`]).
    surface: u64,
    visible: bool,
    /// Between two pictures side by side, in the window's pixels.
    gutter: u32,
    /// Lines over the picture ([`Viewer::set_guides`]).
    guides: Option<Arc<ViewerGuides>>,
    /// Draw the gap again, if one is shown.
    redraw: bool,
    /// Make a working swap chain, on a new device if this one is lost.
    repair: bool,
    /// Not before this ([`HANG_PAUSE`]).
    repair_after: Option<Instant>,
    /// The viewer was dropped.
    closing: bool,
}

impl Wanted {
    /// Advances the surface generation if the size frames render at changed. Returns whether
    /// it did.
    fn update_size(&mut self) -> bool {
        let size = self.quality.render_size(self.window);
        let changed = size != self.size;
        if changed {
            self.size = size;
            self.surface += 1;
        }
        changed
    }

    /// Where two pictures side by side go in the buffer, if there is room for them.
    fn halves(&self) -> Option<[PixelRect; 2]> {
        let (size, window) = (u64::from(self.size.0), u64::from(self.window.0));
        let gutter = (u64::from(self.gutter) * size).div_ceil(window.max(1));
        side_by_side(self.size, u32::try_from(gutter).ok()?)
    }
}

/// A swap chain with its back buffer's view.
struct Chain {
    swapchain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    /// The buffers' size.
    size: (u32, u32),
    /// Something was presented since the buffers were made or resized.
    presented: bool,
    /// A resize or present failed: it needs a repair.
    failed: bool,
    /// Resizes to fail, and what was presented, for tests: DXGI's own count may leave out
    /// presents nobody can see.
    #[cfg(test)]
    fail_resizes: u32,
    #[cfg(test)]
    presents: u32,
    /// Read the picture back before it is presented, into `presented_picture`, for tests:
    /// presenting discards the buffer.
    #[cfg(test)]
    capture: bool,
    #[cfg(test)]
    presented_picture: Option<crate::RgbaImage>,
}

impl Chain {
    /// A swap chain for the window `hwnd` on `device`. A window has one flip-model swap chain
    /// at a time: the one before must be released, with every reference to its buffers.
    fn new(device: &D3d11Device, hwnd: HWND, size: (u32, u32)) -> windows::core::Result<Chain> {
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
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
        // SAFETY: a valid descriptor for our own window; creation may come from any thread.
        let swapchain = unsafe {
            let dxgi_device: IDXGIDevice = device.device.cast()?;
            let factory: IDXGIFactory2 = dxgi_device.GetAdapter()?.GetParent()?;
            let swapchain =
                factory.CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)?;
            // A child window never goes fullscreen; keep DXGI out of the UI thread's message
            // queue (no Alt+Enter handling, no window monitoring).
            let _ = factory.MakeWindowAssociation(
                hwnd,
                DXGI_MWA_FLAGS(DXGI_MWA_NO_ALT_ENTER.0 | DXGI_MWA_NO_WINDOW_CHANGES.0),
            );
            swapchain
        };
        Ok(Chain {
            swapchain,
            rtv: None,
            size,
            presented: false,
            failed: false,
            #[cfg(test)]
            fail_resizes: 0,
            #[cfg(test)]
            presents: 0,
            #[cfg(test)]
            capture: false,
            #[cfg(test)]
            presented_picture: None,
        })
    }

    /// The back buffer at `size`, resizing the buffers if they have another. After a failed
    /// resize they keep their size, so the next call tries again.
    fn back_buffer(
        &mut self,
        device: &D3d11Device,
        size: (u32, u32),
    ) -> windows::core::Result<ID3D11RenderTargetView> {
        if self.size != size {
            self.resize(device, size)?;
            self.size = size;
            self.presented = false;
        }
        if let Some(rtv) = &self.rtv {
            return Ok(rtv.clone());
        }
        let mut rtv = None;
        // SAFETY: back buffer 0 of a flip-model swap chain; one RTV for it.
        unsafe {
            let back: ID3D11Texture2D = self.swapchain.GetBuffer(0)?;
            device
                .device
                .CreateRenderTargetView(&back, None, Some(&mut rtv))?;
        }
        let rtv = rtv.ok_or_else(windows::core::Error::empty)?;
        self.rtv = Some(rtv.clone());
        Ok(rtv)
    }

    fn resize(&mut self, device: &D3d11Device, size: (u32, u32)) -> windows::core::Result<()> {
        self.rtv = None;
        #[cfg(test)]
        if self.fail_resizes > 0 {
            self.fail_resizes -= 1;
            return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL.into());
        }
        // SAFETY: the only back buffer reference (the RTV) was released above and draws
        // unbind it. Flushing runs Direct3D 11's deferred destruction of that view, without
        // which ResizeBuffers can fail.
        unsafe {
            device.context.Flush();
            self.swapchain.ResizeBuffers(
                0,
                size.0,
                size.1,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        }
    }
}

/// The swap chain and what draws into it. See the module docs.
struct Presenter {
    renderer: Renderer,
    /// Or why there is none.
    chain: windows::core::Result<Chain>,
    /// The background is shown (a gap), and drawn again here. Otherwise nothing yet, or a
    /// plan's frame.
    gap: bool,
    /// When the renderer's device took the place of a lost one.
    replaced: Option<Instant>,
}

impl Presenter {
    /// Draws into the back buffer at `size` with `draw` and presents it at the next vertical
    /// blank.
    fn present(
        &mut self,
        size: (u32, u32),
        start: Instant,
        draw: impl FnOnce(&mut Renderer, &ID3D11RenderTargetView) -> Result<RenderStats, RenderError>,
    ) -> Result<PresentInfo, RenderError> {
        // Draws on a lost device do nothing and don't say so.
        if let Some(loss) = self.renderer.device().lost() {
            self.renderer.release_all();
            return Err(RenderError::DeviceLost(loss));
        }
        let Presenter {
            renderer, chain, ..
        } = self;
        let chain = match chain {
            Ok(chain) => chain,
            Err(e) => return Err(RenderError::Device(e.clone())),
        };
        let rtv = chain.back_buffer(renderer.device(), size).map_err(|e| {
            chain.failed = true;
            renderer.on_error(e.into())
        })?;
        let render = draw(renderer, &rtv)?;
        #[cfg(test)]
        if chain.capture {
            chain.presented_picture = Some(crate::testing::read_target(renderer.device(), &rtv));
        }
        let submitting = Instant::now();
        // An occluded window (`DXGI_STATUS_OCCLUDED`, a success) counts as presented: the
        // compositor shows the newest buffer when it is visible again.
        // SAFETY: presenting our swap chain with vsync.
        unsafe { chain.swapchain.Present(1, DXGI_PRESENT(0)) }
            .ok()
            .map_err(|e| {
                chain.failed = true;
                renderer.on_error(e.into())
            })?;
        chain.presented = true;
        // Also when it failed before: a repair on its way then finds nothing to do.
        chain.failed = false;
        #[cfg(test)]
        {
            chain.presents += 1;
        }
        // SAFETY: plain query.
        let present_count = unsafe { chain.swapchain.GetLastPresentCount() }.ok();
        Ok(PresentInfo {
            render,
            presented_at: Instant::now(),
            cpu_time: start.elapsed(),
            submit: submitting.elapsed(),
            present_count,
        })
    }

    /// Whether the picture must wait for a repair.
    fn broken(&self) -> bool {
        self.chain.as_ref().map_or(true, |c| c.failed) || self.renderer.device().lost().is_some()
    }

    /// When a device that hung may be replaced, if not yet ([`HANG_PAUSE`]).
    fn hang_pause(&self) -> Option<Instant> {
        let hung = (self.renderer.device().lost()).is_some_and(|l| l.kind == DeviceLossKind::Hung);
        let due = self.replaced? + HANG_PAUSE;
        (hung && due > Instant::now()).then_some(due)
    }

    /// Whether another repair is due by itself after `repairs` that didn't help.
    fn keeps_trying(&self, repairs: u32) -> bool {
        repairs < REPAIR_ATTEMPTS || self.renderer.device().lost().is_some()
    }

    /// Whether a hidden viewer's draws can be skipped. The first picture is drawn also while
    /// hidden, so that the window never appears without one.
    fn can_skip(&self) -> bool {
        self.chain.as_ref().is_ok_and(|c| c.presented && !c.failed)
    }
}

/// The part of the viewer its own thread shares.
struct Inner {
    hwnd: isize,
    wanted: Mutex<Wanted>,
    /// Wakes the viewer's thread after a change of `wanted`.
    wake: Condvar,
    presenter: Mutex<Presenter>,
    /// Repairs in a row (see [`RECOVERED_AFTER`]). Changed by the viewer's thread alone.
    repairs: AtomicU32,
    on_target_change: TargetListener,
    /// Replacement swap chains to fail, for tests.
    #[cfg(test)]
    fail_chains: AtomicU32,
}

/// The viewer's child window. Dropping it closes the window, on any thread.
struct ViewerWindow(isize);

impl ViewerWindow {
    /// A hidden, disabled child of `parent`, on the parent's thread.
    fn new(parent: isize) -> windows::core::Result<ViewerWindow> {
        register_class();
        // SAFETY: creating a child window of a live parent on the parent's thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                w!("FramecutViewer"),
                w!(""),
                WS_CHILD | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                INITIAL_SIZE.0 as i32,
                INITIAL_SIZE.1 as i32,
                Some(HWND(parent as *mut _)),
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?
        };
        Ok(ViewerWindow(hwnd.0 as isize))
    }

    fn hwnd(&self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

impl Drop for ViewerWindow {
    fn drop(&mut self) {
        // The last reference often goes on a playback thread, where DestroyWindow fails (only
        // the creating thread may destroy a window) and the child, possibly still visible with
        // its last picture, would stay over the UI. There, ask the owner thread to close it:
        // WM_CLOSE's default handling destroys the window. Posting never blocks.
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

/// A child window that shows video. Create it on the parent window's UI thread and call
/// `set_bounds` and `set_visible` there: they return at once, whatever is being drawn, as do
/// `set_preview_quality`, `target` and `device`. Everything else may wait for the display or for another
/// thread's draw: call it from any thread but the UI's. It may be dropped on any thread, also
/// while others draw.
pub struct Viewer {
    inner: Arc<Inner>,
    window: ViewerWindow,
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer")
            .field("hwnd", &format_args!("{:#x}", self.inner.hwnd))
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

impl Inner {
    fn wanted(&self) -> MutexGuard<'_, Wanted> {
        self.wanted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for whoever draws. Never on the UI thread.
    fn presenter(&self) -> MutexGuard<'_, Presenter> {
        self.presenter.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes `wanted` and wakes the viewer's thread if there is something for it to do.
    fn ask(&self, change: impl FnOnce(&mut Wanted)) {
        let mut w = self.wanted();
        change(&mut w);
        if w.redraw || w.repair || w.closing {
            self.wake.notify_one();
        }
    }

    /// Has the viewer's thread repair the viewer when `device` is lost, also while nothing is
    /// drawn.
    fn watch(self: &Arc<Inner>, device: &D3d11Device) {
        let inner: Weak<Inner> = Arc::downgrade(self);
        device.watch().on_loss(move |_| {
            if let Some(inner) = inner.upgrade() {
                inner.ask(|w| w.repair = true);
            }
        });
    }

    /// [`Presenter::present`], asking for a repair if the swap chain or device failed.
    fn present(
        &self,
        p: &mut Presenter,
        size: (u32, u32),
        start: Instant,
        draw: impl FnOnce(&mut Renderer, &ID3D11RenderTargetView) -> Result<RenderStats, RenderError>,
    ) -> Result<PresentInfo, RenderError> {
        let result = p.present(size, start, draw);
        match &result {
            Ok(_) => {
                let mut w = self.wanted();
                // This present is as good as the redraw someone asked for meanwhile.
                w.redraw &= w.size != size;
            }
            Err(_) if p.broken() => self.ask(|w| w.repair = true),
            // This frame's own failure; the next one may well work.
            Err(_) => {}
        }
        result
    }

    /// Draws the background if a gap is shown and the viewer is on screen.
    fn draw_gap(&self, p: &mut Presenter) -> Result<Option<PresentInfo>, RenderError> {
        let start = Instant::now();
        if !p.gap {
            return Ok(None);
        }
        let (size, visible) = {
            let w = self.wanted();
            (w.size, w.visible)
        };
        if !visible && p.can_skip() {
            // Drawn when it is shown again (`set_visible`).
            return Ok(Some(skipped(start)));
        }
        self.present(p, size, start, |renderer, rtv| {
            // SAFETY: clearing our own back buffer.
            unsafe {
                let context = &renderer.device().context;
                context.ClearRenderTargetView(rtv, &VIEWER_BACKGROUND);
            }
            Ok(RenderStats::default())
        })
        .map(Some)
    }

    /// Draws again if that is still asked for once the thread that draws now is done.
    fn redraw(&self) {
        let mut p = self.presenter();
        if !std::mem::take(&mut self.wanted().redraw) {
            return;
        }
        if let Err(e) = self.draw_gap(&mut p) {
            let again = p.keeps_trying(self.repairs.load(Ordering::Relaxed));
            let mut w = self.wanted();
            // Repairs that don't help end here, or this redraw would ask for them forever.
            w.repair &= again;
            if !w.closing {
                log::warn!("cannot redraw the viewer: {e}");
            }
        }
    }

    /// Makes the viewer able to present again, then has its picture drawn: by whoever binds
    /// frame plans, the background here meanwhile.
    fn repair(self: &Arc<Inner>) {
        let pause = self.presenter().hang_pause();
        if pause.is_some() {
            let mut w = self.wanted();
            w.repair = true;
            w.repair_after = pause;
            return;
        }
        let attempt = self.repairs.load(Ordering::Relaxed).saturating_add(1);
        let device = self.wanted().gpu.device.id();
        let result = self.rebuild();
        if matches!(result, Ok(false)) {
            return;
        }
        self.repairs.store(attempt, Ordering::Relaxed);
        if let Err(e) = result {
            let again = self.presenter().keeps_trying(attempt);
            let (closing, moved) = {
                let mut w = self.wanted();
                w.repair |= again;
                (w.closing, w.gpu.device.id() != device)
            };
            if closing {
                return;
            }
            if attempt <= REPAIR_ATTEMPTS {
                log::warn!("cannot restore the viewer (attempt {attempt}): {e}");
            }
            if moved {
                // On a new device, only its swap chain is missing: what others still hold of
                // the old one may be in the way.
                self.on_target_change.notify();
            }
            return;
        }
        if self.wanted().closing {
            return;
        }
        self.on_target_change.notify();
        self.redraw();
    }

    /// Replaces what doesn't work. Returns false if nothing was broken.
    fn rebuild(self: &Arc<Inner>) -> Result<bool, RenderError> {
        let (old, lost) = {
            let mut p = self.presenter();
            let Presenter {
                renderer, chain, ..
            } = &mut *p;
            let device = Arc::clone(renderer.device());
            let lost = device.lost().is_some();
            if !lost && let Ok(chain) = chain {
                if !chain.failed {
                    return Ok(false);
                }
                let size = self.wanted().size;
                if chain.size != size && chain.back_buffer(&device, size).is_ok() {
                    // A resize that failed before works now.
                    chain.failed = false;
                    self.repaired();
                    return Ok(true);
                }
            }
            // Nothing of the old swap chain may stay: a window has one at a time.
            *chain = Err(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE.into());
            if lost {
                // Decoders and frames of the old device are of no use anymore.
                renderer.release_all();
            }
            release_deferred(&device);
            (device, lost)
        };
        // Without the lock: making a device takes a while, and making a swap chain can send
        // the window's thread a message and wait for it. That thread may be waiting for one
        // that wants to draw (joining it, on quitting), whose shows fail meanwhile instead.
        let renderer = if lost {
            Some(Renderer::new(self.replacement(&old)?)?)
        } else {
            None
        };
        let device = renderer
            .as_ref()
            .map_or(old, |renderer| Arc::clone(renderer.device()));
        let size = self.wanted().size;
        let chain = Chain::new(&device, HWND(self.hwnd as *mut _), size);
        #[cfg(test)]
        let chain = match self.fail_chains.load(Ordering::Relaxed) {
            0 => chain,
            n => {
                self.fail_chains.store(n - 1, Ordering::Relaxed);
                Err(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE.into())
            }
        };

        let mut p = self.presenter();
        if let Some(renderer) = renderer {
            {
                let mut w = self.wanted();
                w.gpu = Gpu::of(&renderer);
                w.surface += 1;
            }
            p.renderer = renderer;
            p.replaced = Some(Instant::now());
            log::info!(
                "the viewer continues on a new device ({})",
                device.adapter_name()
            );
        }
        p.chain = chain;
        let failed = p.chain.as_ref().err().cloned();
        if failed.is_none() {
            // Until the plan's frame is bound again, the background, not an undefined buffer.
            p.gap = true;
            self.repaired();
        }
        if lost {
            // After `repaired`, which would drop the request if this device is lost already.
            self.watch(&device);
        }
        match failed {
            Some(e) => Err(device.classify(e.into())),
            None => Ok(true),
        }
    }

    /// A device to go on with instead of the lost `old`. Windows' software renderer is there
    /// also while a driver is being installed; settling for it at once would leave the viewer
    /// and the decoders on the CPU until the next start.
    fn replacement(&self, old: &D3d11Device) -> Result<Arc<D3d11Device>, RenderError> {
        let device = old.replacement()?;
        let repairs = self.repairs.load(Ordering::Relaxed);
        if device.is_software() && !old.is_software() && repairs < SOFTWARE_AFTER {
            return Err(windows::core::Error::from(DXGI_ERROR_NOT_CURRENTLY_AVAILABLE).into());
        }
        Ok(device)
    }

    /// The viewer can present again. The caller holds the presenter's lock, so shows that
    /// failed asked for what is done now, and one that fails from here on asks again.
    fn repaired(&self) {
        let mut w = self.wanted();
        w.repair = false;
        w.repair_after = None;
        w.redraw = true;
    }
}

/// Has Direct3D 11 destroy what was released: it defers that to the next flush, and a swap
/// chain that still exists keeps its window from getting another. (Draws leave nothing bound.)
fn release_deferred(device: &D3d11Device) {
    // SAFETY: submitting recorded work on the device's immediate context.
    unsafe { device.context.Flush() };
}

/// [`GUTTER`] in the window's pixels.
fn gutter(hwnd: HWND) -> u32 {
    // SAFETY: a plain query of our own window. 0 if it fails.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    match dpi {
        0 => GUTTER,
        dpi => (GUTTER * dpi + 48) / 96,
    }
}

/// What a show that drew nothing reports, for a hidden viewer.
fn skipped(start: Instant) -> PresentInfo {
    PresentInfo {
        render: RenderStats::default(),
        presented_at: Instant::now(),
        cpu_time: start.elapsed(),
        submit: Duration::ZERO,
        present_count: None,
    }
}

/// How long the next repair must wait after the last one, given how many there were in a row.
fn repair_pause(repairs: u32) -> Duration {
    let Some(doublings) = repairs.checked_sub(1) else {
        return Duration::ZERO;
    };
    let pause = REPAIR_PAUSE.saturating_mul(1 << doublings.min(16));
    pause.min(REPAIR_PAUSE_MAX)
}

/// The viewer's own thread: see the module docs.
fn work(inner: &Arc<Inner>) {
    let mut last_repair: Option<Instant> = None;
    loop {
        let repair = {
            let mut w = inner.wanted();
            loop {
                if w.closing {
                    return;
                }
                if last_repair.is_some_and(|last| last.elapsed() >= RECOVERED_AFTER) {
                    inner.repairs.store(0, Ordering::Relaxed);
                }
                let paced = last_repair
                    .map(|last| last + repair_pause(inner.repairs.load(Ordering::Relaxed)));
                let pause = paced.max(w.repair_after).map_or(Duration::ZERO, |due| {
                    due.saturating_duration_since(Instant::now())
                });
                if w.repair && pause.is_zero() {
                    w.repair = false;
                    break true;
                }
                if w.redraw {
                    break false;
                }
                w = if w.repair {
                    let woken = inner.wake.wait_timeout(w, pause);
                    woken.unwrap_or_else(|e| e.into_inner()).0
                } else {
                    inner.wake.wait(w).unwrap_or_else(|e| e.into_inner())
                };
            }
        };
        if repair {
            last_repair = Some(Instant::now());
            inner.repair();
        } else {
            inner.redraw();
        }
    }
}

impl Viewer {
    /// Creates the viewer as a hidden child of `parent` (an `HWND` as an integer).
    pub fn new(device: Arc<D3d11Device>, parent: isize) -> Result<Arc<Viewer>, RenderError> {
        let window = ViewerWindow::new(parent)?;
        let chain = Chain::new(&device, window.hwnd(), INITIAL_SIZE)?;
        let renderer = Renderer::new(Arc::clone(&device))?;
        let inner = Arc::new(Inner {
            hwnd: window.0,
            wanted: Mutex::new(Wanted {
                gpu: Gpu::of(&renderer),
                window: INITIAL_SIZE,
                quality: PreviewQuality::Full,
                size: INITIAL_SIZE,
                surface: 0,
                visible: false,
                gutter: gutter(window.hwnd()),
                guides: None,
                redraw: false,
                repair: false,
                repair_after: None,
                closing: false,
            }),
            wake: Condvar::new(),
            presenter: Mutex::new(Presenter {
                renderer,
                chain: Ok(chain),
                gap: false,
                replaced: None,
            }),
            repairs: AtomicU32::new(0),
            on_target_change: TargetListener::default(),
            #[cfg(test)]
            fail_chains: AtomicU32::new(0),
        });
        let worker = Arc::clone(&inner);
        std::thread::Builder::new()
            .name("framecut-viewer".into())
            .spawn(move || work(&worker))
            .map_err(|e| {
                RenderError::Unsupported(format!("cannot start the viewer's thread: {e}"))
            })?;
        inner.watch(&device);
        Ok(Arc::new(Viewer { inner, window }))
    }

    /// Places the viewer in physical pixels relative to the parent's client area. The current
    /// picture is asked for again at the new size ([`Viewer::set_on_target_change`]). Call only
    /// when the bounds change.
    pub fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
        let (w, h) = (width.max(1), height.max(1));
        // SAFETY: moving our own child window.
        unsafe {
            let _ = SetWindowPos(
                self.window.hwnd(),
                None,
                x,
                y,
                w as i32,
                h as i32,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        // The window may have moved to a display with another scale.
        let gutter = gutter(self.window.hwnd());
        let mut changed = false;
        self.inner.ask(|wanted| {
            wanted.window = (w, h);
            wanted.gutter = gutter;
            changed = wanted.update_size();
            wanted.redraw |= changed;
        });
        if changed {
            self.inner.on_target_change.notify();
        }
    }

    /// Renders the frames that follow at `quality` (see [`PreviewQuality`]). Reduced, the swap
    /// chain's buffer shrinks and the compositor scales it to the window, which costs nothing
    /// here.
    pub fn set_preview_quality(&self, quality: PreviewQuality) {
        let mut changed = false;
        self.inner.ask(|wanted| {
            wanted.quality = quality;
            changed = wanted.update_size();
        });
        if changed {
            self.inner.on_target_change.notify();
        }
    }

    /// Shows or hides the viewer. While hidden, shows draw nothing; shown again, the current
    /// picture is asked for again ([`Viewer::set_on_target_change`]).
    pub fn set_visible(&self, visible: bool) {
        let mut shown = false;
        self.inner.ask(|wanted| {
            shown = visible && !wanted.visible;
            wanted.visible = visible;
            wanted.redraw |= shown;
        });
        // SAFETY: showing or hiding our own child window without activating it.
        unsafe {
            let show = if visible { SW_SHOWNA } else { SW_HIDE };
            let _ = ShowWindow(self.window.hwnd(), show);
        }
        if shown {
            self.inner.on_target_change.notify();
        }
    }

    /// Draws `guides` over the pictures that follow, or none. The current picture is asked for
    /// again ([`Viewer::set_on_target_change`]) when that changes something. Pictures alone
    /// have guides: not the background, and nothing that isn't presented here.
    pub fn set_guides(&self, guides: Option<ViewerGuides>) {
        let guides = guides.map(Arc::new);
        let mut changed = false;
        self.inner.ask(|wanted| {
            changed = wanted.guides != guides;
            wanted.guides = guides;
        });
        if changed {
            self.inner.on_target_change.notify();
        }
    }

    /// Calls `listener` when the picture must be drawn again by whoever binds frame plans: the
    /// target changed (size, quality step), the guides did, the viewer is shown again, a swap
    /// chain that failed works again, or a lost device was replaced. It then binds its retained frame
    /// with [`Viewer::target`] and shows it. Replaces any listener set before.
    ///
    /// Another [`Target::device`] than before means that the old device is lost: every frame
    /// and decoder made on it is useless, so open decoders on [`Viewer::device`] again and
    /// decode the retained frame anew. Until the replacement is there (at once, or some
    /// seconds into a driver update) shows fail with [`RenderError::DeviceLost`].
    ///
    /// The listener runs on the thread that made the change, often the UI's: it must only
    /// pass the request on, never draw or wait. It may call [`Viewer::target`].
    pub fn set_on_target_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        self.inner.on_target_change.set(listener);
    }

    /// What frame plans for this viewer are bound for: the size the next present renders at
    /// (the window's, smaller at reduced quality), `output` with 8-bit dither, the
    /// background as the matte around fitted files, the device and the surface generation.
    pub fn target(&self, output: OutputEncoding) -> Target {
        let w = self.inner.wanted();
        sink_target(&w.gpu.device, w.size, output, VIEWER_BACKGROUND, w.surface)
    }

    /// Uploads the titles and LUTs `plan` draws, gets the compositing shaders ready if it may
    /// need them and hands decoders' queued work to the GPU. For the decode thread, well
    /// before [`Viewer::show_plan`]; takes no lock `show_plan` holds while drawing.
    pub fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        let gpu = self.inner.wanted().gpu.clone();
        gpu.prepare_plan(plan)
    }

    /// Draws `plan` and presents it at the next vertical blank. A plan without layers shows
    /// the background (a gap). Fails with [`RenderError::TargetChanged`], presenting nothing
    /// and keeping the current picture, when the plan was bound for another size, surface
    /// generation or device than [`Viewer::target`] gives now. While the viewer is hidden it
    /// draws nothing.
    ///
    /// The viewer keeps no reference to the plan beyond the GPU's reading of its frames: the
    /// engine retains its frame for redraws ([`Viewer::set_on_target_change`] says when one is
    /// needed).
    pub fn show_plan(&self, plan: &FramePlan<'_>) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut p = self.inner.presenter();
        let t = &plan.target;
        let size = (t.width, t.height);
        let (visible, guides, window) = {
            let w = self.inner.wanted();
            if size != w.size || t.surface != w.surface || t.device != w.gpu.device.id() {
                return Err(RenderError::TargetChanged);
            }
            (w.visible, w.guides.clone(), w.window)
        };
        p.gap = false;
        if !visible && p.can_skip() {
            // `set_visible` has the engine show it when the viewer is shown again.
            return Ok(skipped(start));
        }
        self.inner.present(&mut p, size, start, |renderer, rtv| {
            renderer.release_half();
            let stats = renderer.draw_plan(plan, rtv, VIEWER_BACKGROUND)?;
            if let Some(guides) = guides
                && stats.layers > 0
            {
                renderer.draw_guides(&guides, rtv, size, window)?;
            }
            Ok(stats)
        })
    }

    /// What the two plans of [`Viewer::show_pair`] are bound for: [`Viewer::target`], about half
    /// as large in both directions. `None` while the viewer is too small for two pictures.
    pub fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        let w = self.inner.wanted();
        let [half, _] = w.halves()?;
        let size = (half.width, half.height);
        let device = &w.gpu.device;
        Some(sink_target(
            device,
            size,
            output,
            VIEWER_BACKGROUND,
            w.surface,
        ))
    }

    /// Draws two plans side by side, left and right on the background, and presents them at the
    /// next vertical blank, like [`Viewer::show_plan`]. `None` leaves its half empty. Fails with
    /// [`RenderError::TargetChanged`] when a plan was bound for another target than
    /// [`Viewer::pair_target`] gives now. They have no guides ([`Viewer::set_guides`]).
    pub fn show_pair(
        &self,
        plans: [Option<&FramePlan<'_>>; 2],
    ) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut p = self.inner.presenter();
        let (size, places, visible) = {
            let w = self.inner.wanted();
            let Some(places) = w.halves() else {
                return Err(RenderError::TargetChanged);
            };
            let half = (places[0].width, places[0].height);
            let bound = plans.iter().flatten().all(|plan| {
                let t = &plan.target;
                (t.width, t.height) == half
                    && t.surface == w.surface
                    && t.device == w.gpu.device.id()
            });
            if !bound {
                return Err(RenderError::TargetChanged);
            }
            (w.size, places, w.visible)
        };
        p.gap = false;
        if !visible && p.can_skip() {
            // As in `show_plan`.
            return Ok(skipped(start));
        }
        self.inner.present(&mut p, size, start, |renderer, rtv| {
            renderer.draw_pair(plans, rtv, places, VIEWER_BACKGROUND)
        })
    }

    /// Shows only the background (a gap in the timeline) and releases every GPU resource the
    /// viewer's renderer holds (see [`Renderer::release_all`]).
    pub fn show_gap(&self) -> Result<PresentInfo, RenderError> {
        let start = Instant::now();
        let mut p = self.inner.presenter();
        p.gap = true;
        p.renderer.release_all();
        let info = self.inner.draw_gap(&mut p)?;
        Ok(info.unwrap_or_else(|| skipped(start)))
    }

    /// The device the viewer draws on now. Another one after a loss.
    pub fn device(&self) -> Arc<D3d11Device> {
        Arc::clone(&self.inner.wanted().gpu.device)
    }
}

/// What tests see of the pictures presented.
#[cfg(test)]
impl Viewer {
    /// Reads what is presented from now on back before it is.
    pub(crate) fn capture(&self, on: bool) {
        let mut p = self.inner.presenter();
        let chain = p.chain.as_mut().unwrap_or_else(|e| panic!("{e}"));
        chain.capture = on;
        chain.presented_picture = None;
    }

    /// The picture presented last while capturing. A swap chain that replaced another doesn't
    /// capture.
    pub(crate) fn captured(&self) -> Option<crate::RgbaImage> {
        let p = self.inner.presenter();
        p.chain.as_ref().ok()?.presented_picture.clone()
    }

    /// Where two pictures side by side go.
    pub(crate) fn places(&self) -> Option<[PixelRect; 2]> {
        self.inner.wanted().halves()
    }

    pub(crate) fn resources(&self) -> crate::Resources {
        self.inner.presenter().renderer.resources()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // Ends the viewer's thread without waiting for it; the window closes next, with
        // `window`. Whoever still draws finishes that draw first.
        self.inner.ask(|w| w.closing = true);
    }
}

impl fc_playback::VideoSink for Viewer {
    fn device(&self) -> Option<Arc<dyn fc_media::GpuDevice>> {
        Some(Viewer::device(self))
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
        Ok(Viewer::show_gap(self)?.into())
    }

    fn pair_target(&self, output: OutputEncoding) -> Option<Target> {
        Viewer::pair_target(self, output)
    }

    fn show_pair(
        &self,
        plans: [Option<&FramePlan<'_>>; 2],
    ) -> Result<fc_playback::SinkPresent, fc_playback::SinkError> {
        Ok(Viewer::show_pair(self, plans)?.into())
    }

    fn set_preview_quality(&self, quality: PreviewQuality, _: bool) -> bool {
        // The engine redraws: the viewer holds no frame of a plan.
        Viewer::set_preview_quality(self, quality);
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

/// On WARP, with children of a window that is never shown.
#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    use fc_render::{Fill, GuideRect, GuideStyle};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    };
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    use super::*;
    use crate::testing::{
        HiddenWindow, PATIENCE, colored, pump, side_by_side_on, solid, wait_for, wait_until, warp,
        warp_as_a_card,
    };

    /// The parent, declared after the viewer in each test so that it goes last.
    fn viewer(parent: &HiddenWindow) -> Option<Arc<Viewer>> {
        Some(Viewer::new(warp()?, parent.id()).expect("a viewer"))
    }

    /// The size the picture was last presented at, once nothing is left to do.
    fn presented_size(viewer: &Viewer) -> Option<(u32, u32)> {
        let p = viewer.inner.presenter();
        let w = viewer.inner.wanted();
        let chain = p.chain.as_ref().ok()?;
        (chain.presented && !w.redraw && !w.repair).then_some(chain.size)
    }

    /// Shows a plan's picture, bound for the viewer as it is now.
    fn show(viewer: &Viewer) -> Result<PresentInfo, RenderError> {
        let target = viewer.target(OutputEncoding::Rec709);
        solid(target, |plan| viewer.show_plan(plan))
    }

    fn presents(viewer: &Viewer) -> u32 {
        let p = viewer.inner.presenter();
        p.chain.as_ref().expect("a swap chain").presents
    }

    #[test]
    fn the_ui_thread_never_waits_for_a_draw() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        // Another thread presents, and the display makes it wait until the UI is through.
        let (drawing, started) = mpsc::channel();
        let (ui_done, wait) = mpsc::channel();
        let present = std::thread::spawn({
            let viewer = Arc::clone(&viewer);
            move || {
                let _presenter = viewer.inner.presenter();
                drawing.send(()).unwrap();
                wait.recv_timeout(PATIENCE).is_ok()
            }
        });
        started.recv().unwrap();
        for i in 1..=20 {
            viewer.set_bounds(0, 0, 64 + i, 48);
            viewer.set_visible(i % 2 == 0);
            viewer.set_preview_quality(PreviewQuality::Full);
            assert_eq!(viewer.target(OutputEncoding::Rec709).width, 64 + i);
            let _ = viewer.device();
        }
        let _ = ui_done.send(());
        assert!(present.join().unwrap(), "a UI call waited for the draw");
    }

    #[test]
    fn whoever_binds_plans_hears_of_every_new_target_and_a_gap_follows_by_itself() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        viewer.set_on_target_change(move || tx.send(()).unwrap());
        viewer.set_visible(true);
        viewer.set_bounds(0, 0, 64, 48);
        assert_eq!(changes.try_iter().count(), 2);
        assert_eq!(show(&viewer).unwrap().render.layers, 1);
        assert_eq!(presented_size(&viewer), Some((64, 48)));

        // Moved but not resized: nothing to draw, nothing to bind again.
        let (before, target) = (presents(&viewer), viewer.target(OutputEncoding::Rec709));
        viewer.set_bounds(5, 5, 64, 48);
        assert_eq!(viewer.target(OutputEncoding::Rec709), target);
        assert_eq!(changes.try_iter().count(), 0);

        for i in 1..=30 {
            viewer.set_bounds(0, 0, 64 + i, 48);
        }
        assert_eq!(changes.try_iter().count(), 30);
        // The plan's frame is its owner's to draw again, for the new target.
        let old = solid(target, |plan| viewer.show_plan(plan));
        assert!(matches!(old, Err(RenderError::TargetChanged)));
        assert_eq!(presents(&viewer), before);
        show(&viewer).unwrap();
        assert_eq!(presented_size(&viewer), Some((94, 48)));
        viewer.set_preview_quality(PreviewQuality::Reduced);
        assert_eq!(changes.try_iter().count(), 1);
        let reduced = PreviewQuality::Reduced.render_size((94, 48));
        show(&viewer).unwrap();
        assert_eq!(presented_size(&viewer), Some(reduced));

        viewer.set_preview_quality(PreviewQuality::Full);
        viewer.show_gap().unwrap();
        viewer.set_bounds(0, 0, 80, 60);
        wait_until("the background at the new size", || {
            presented_size(&viewer) == Some((80, 60))
        });
    }

    /// What the next show presents.
    fn presented(viewer: &Viewer, show: impl FnOnce(&Viewer)) -> crate::RgbaImage {
        viewer.capture(true);
        show(viewer);
        let picture = viewer.captured().expect("a picture was presented");
        viewer.capture(false);
        picture
    }

    fn guides() -> ViewerGuides {
        let rect = |margin: f32, style| GuideRect {
            x0: margin,
            y0: margin,
            x1: 1.0 - margin,
            y1: 1.0 - margin,
            style,
        };
        ViewerGuides {
            rects: vec![
                rect(0.035, GuideStyle::Outer),
                rect(0.1, GuideStyle::Inner),
                rect(0.3, GuideStyle::Selected),
            ],
            center_cross: true,
            accent: [0.2, 0.6, 1.0],
            line: 1.0,
        }
    }

    /// `fills` over `picture` on the CPU.
    fn with_fills(mut picture: crate::RgbaImage, fills: &[Fill]) -> crate::RgbaImage {
        for f in fills {
            for y in f.rect.y as u32..f.rect.y as u32 + f.rect.height {
                for x in f.rect.x as u32..f.rect.x as u32 + f.rect.width {
                    let at = ((y * picture.width + x) * 4) as usize;
                    for (p, c) in picture.pixels[at..at + 3].iter_mut().zip(f.color) {
                        let v = c * 255.0 + (1.0 - f.color[3]) * f32::from(*p);
                        *p = v.round() as u8;
                    }
                }
            }
        }
        picture
    }

    #[test]
    fn guides_are_drawn_over_the_picture_and_leave_with_it() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        viewer.set_visible(true);
        viewer.set_bounds(0, 0, 160, 90);
        viewer.set_on_target_change(move || tx.send(()).unwrap());
        let picture = |viewer: &Viewer| {
            presented(viewer, |v| {
                show(v).unwrap();
            })
        };
        let bare = picture(&viewer);

        // One redraw is asked for per change, on the target there is.
        let target = viewer.target(OutputEncoding::Rec709);
        viewer.set_guides(Some(guides()));
        viewer.set_guides(Some(guides()));
        assert_eq!(changes.try_iter().count(), 1);
        assert_eq!(viewer.target(OutputEncoding::Rec709), target);

        let lined = picture(&viewer);
        let want = with_fills(bare.clone(), &guides().fills((160, 90), (160, 90)));
        assert_ne!(want.pixels, bare.pixels);
        // The two may round a half differently, once for each line over a pixel.
        let off = lined.pixels.iter().zip(&want.pixels);
        let off = off.map(|(a, b)| a.abs_diff(*b)).max();
        assert!(off <= Some(2), "{off:?}");
        let pixel = |image: &crate::RgbaImage, x: usize, y: usize| {
            let at = (y * image.width as usize + x) * 4;
            <[u8; 3]>::try_from(&image.pixels[at..at + 3]).unwrap()
        };
        assert_eq!(pixel(&lined, 48, 40), [51, 153, 255], "the selected box");
        assert_eq!(pixel(&lined, 60, 40), pixel(&bare, 60, 40));

        // Neither a gap nor the pictures after it have any.
        let gap = |v: &Viewer| {
            v.show_gap().unwrap();
        };
        let background = presented(&viewer, gap).pixels;
        let (pixels, _) = background.as_chunks::<4>();
        assert!(pixels.iter().all(|p| *p == pixels[0]));
        viewer.set_guides(None);
        viewer.set_guides(None);
        assert_eq!(changes.try_iter().count(), 1);
        assert_eq!(picture(&viewer).pixels, bare.pixels);
    }

    /// The compositor stretches a reduced picture to the window: the lines stay where they are
    /// and as wide as they can.
    #[test]
    fn guides_follow_the_size_and_quality_of_the_picture() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        let wide = ViewerGuides {
            line: 4.0,
            ..guides()
        };
        for (window, quality) in [
            ((200, 100), PreviewQuality::Full),
            ((90, 160), PreviewQuality::Full),
            ((1600, 900), PreviewQuality::Reduced),
        ] {
            viewer.set_bounds(0, 0, window.0, window.1);
            viewer.set_preview_quality(quality);
            let size = quality.render_size(window);
            let picture = |viewer: &Viewer| {
                presented(viewer, |v| {
                    show(v).unwrap();
                })
            };
            viewer.set_guides(None);
            let bare = picture(&viewer);
            assert_eq!((bare.width, bare.height), size);
            viewer.set_guides(Some(wide.clone()));
            let want = with_fills(bare, &wide.fills(size, window));
            let off = picture(&viewer);
            let off = off.pixels.iter().zip(&want.pixels);
            let off = off.map(|(a, b)| a.abs_diff(*b)).max();
            assert!(off <= Some(2), "{window:?} {quality:?}: {off:?}");
        }
    }

    #[test]
    fn two_pictures_go_side_by_side() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        assert_eq!(viewer.pair_target(OutputEncoding::Rec709), None, "no room");
        viewer.set_visible(true);
        viewer.set_guides(Some(guides()));
        let red = [0.7, 0.1, 0.2];
        for window in [(200, 100), (161, 91), (90, 160)] {
            viewer.set_bounds(0, 0, window.0, window.1);
            let one = viewer.target(OutputEncoding::Rec709);
            let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
            assert_eq!(
                Target {
                    width: one.width,
                    height: one.height,
                    ..target
                },
                one
            );
            let [left, right] = solid(target, |a| {
                colored(red, target, |b| {
                    let mut p = viewer.inner.presenter();
                    [a, b].map(|plan| p.renderer.render_plan_to_image(plan).unwrap())
                })
            });
            assert_ne!(left.pixels, right.pixels);
            let places = viewer.places().unwrap();
            for shown in [[true, true], [true, false], [false, true], [false, false]] {
                let pair = presented(&viewer, |v| {
                    solid(target, |a| {
                        colored(red, target, |b| {
                            let plans = [shown[0].then_some(a), shown[1].then_some(b)];
                            let info = v.show_pair(plans).unwrap();
                            let count = shown.iter().filter(|s| **s).count();
                            assert_eq!(usize::from(info.render.layers), count);
                        })
                    });
                });
                assert_eq!((pair.width, pair.height), window);
                let halves = [shown[0].then_some(&left), shown[1].then_some(&right)];
                let want = side_by_side_on(VIEWER_BACKGROUND, window, places, halves);
                assert!(pair.pixels == want.pixels, "{window:?} {shown:?}");
            }
            let bytes = target.width as usize * target.height as usize * 4;
            assert_eq!(viewer.resources().pair_bytes, bytes);
        }
        // One picture again needs nothing of it, nor does the background.
        show(&viewer).unwrap();
        assert_eq!(viewer.resources().pair_bytes, 0);
        let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
        solid(target, |plan| viewer.show_pair([Some(plan), None])).unwrap();
        viewer.show_gap().unwrap();
        assert_eq!(viewer.resources().pair_bytes, 0);
    }

    #[test]
    fn two_pictures_are_refused_and_skipped_like_one() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        viewer.set_bounds(0, 0, 160, 90);
        show(&viewer).unwrap();
        let before = presents(&viewer);
        let pair = |target| solid(target, |plan| viewer.show_pair([None, Some(plan)]));
        let refused =
            |result: Result<PresentInfo, _>| matches!(result, Err(RenderError::TargetChanged));
        let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
        assert!(refused(pair(viewer.target(OutputEncoding::Rec709))));
        for other in [
            Target {
                surface: target.surface + 1,
                ..target
            },
            Target {
                device: target.device + 1,
                ..target
            },
        ] {
            assert!(refused(pair(other)), "{other:?}");
        }
        viewer.set_bounds(0, 0, 200, 90);
        assert!(refused(pair(target)), "bound for the size before");
        let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
        viewer.set_bounds(0, 0, 8, 90);
        assert!(refused(pair(target)), "no room");
        assert_eq!(presents(&viewer), before);

        viewer.set_bounds(0, 0, 160, 90);
        let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
        pair(target).unwrap();
        assert_eq!(presents(&viewer), before + 1);
        viewer.set_visible(false);
        assert_eq!(pair(target).unwrap().present_count, None);
        assert_eq!(presents(&viewer), before + 1);

        // Lost, it says so, and keeps nothing of the device.
        viewer.set_visible(true);
        let old = viewer.device();
        old.watch().pretend_lost_unheard(DXGI_ERROR_DEVICE_HUNG);
        assert!(matches!(pair(target), Err(RenderError::DeviceLost(_))));
        wait_until("another device", || viewer.device().id() != old.id());
        let target = viewer.pair_target(OutputEncoding::Rec709).unwrap();
        assert_ne!(target.device, old.id());
        wait_until("a pair on it", || {
            pump();
            pair(target).is_ok()
        });
    }

    #[test]
    fn a_hidden_viewer_draws_its_first_picture_and_then_nothing() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let first = show(&viewer).unwrap();
        assert_eq!(first.render.layers, 1, "ready before the window appears");
        let before = presents(&viewer);
        for _ in 0..3 {
            let hidden = show(&viewer).unwrap();
            assert_eq!((hidden.render.layers, hidden.present_count), (0, None));
        }
        viewer.show_gap().unwrap();
        show(&viewer).unwrap();
        assert_eq!(presents(&viewer), before);
        // Shown again, whoever binds plans is asked for the picture.
        let (tx, changes) = mpsc::channel();
        viewer.set_on_target_change(move || tx.send(()).unwrap());
        viewer.set_visible(true);
        assert_eq!(changes.try_iter().count(), 1);
        assert_eq!(show(&viewer).unwrap().render.layers, 1);
        assert_eq!(presents(&viewer), before + 1);
    }

    /// The swap chain still has the last picture: a gap that came while the viewer was hidden
    /// must cover it.
    #[test]
    fn a_gap_shown_while_hidden_is_there_when_the_viewer_is_shown() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        show(&viewer).unwrap();
        viewer.set_visible(false);
        let before = presents(&viewer);
        fc_playback::VideoSink::show_gap(&*viewer).unwrap();
        assert_eq!(presents(&viewer), before);
        viewer.set_visible(true);
        wait_until("the background in place of the old picture", || {
            presents(&viewer) == before + 1
        });
    }

    #[test]
    fn a_failed_resize_is_tried_again() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        viewer.show_gap().unwrap();
        // The first time the resize itself works again, then only a new swap chain does.
        for (fails, size) in [(1, (80, 60)), (2, (90, 60))] {
            let (tx, changes) = mpsc::channel();
            viewer.set_on_target_change(move || {
                let _ = tx.send(());
            });
            viewer
                .inner
                .presenter()
                .chain
                .as_mut()
                .unwrap_or_else(|e| panic!("{e}"))
                .fail_resizes = fails;
            viewer.set_bounds(0, 0, size.0, size.1);
            wait_for(&changes, "the change of bounds");
            wait_for(&changes, "word of the repair, for whoever binds plans");
            wait_until("the background after a failed resize", || {
                presented_size(&viewer) == Some(size)
            });
            assert!(!viewer.inner.presenter().broken());
        }
    }

    #[test]
    fn a_lost_device_is_replaced_also_while_idle() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        viewer.set_visible(true);
        viewer.set_bounds(0, 0, 64, 48);
        show(&viewer).unwrap();
        viewer.set_on_target_change(move || tx.send(()).unwrap());
        for (code, kind) in [
            (DXGI_ERROR_DEVICE_HUNG, DeviceLossKind::Hung),
            (DXGI_ERROR_DEVICE_RESET, DeviceLossKind::Reset),
        ] {
            let old = viewer.device();
            let before = viewer.target(OutputEncoding::Rec709);
            // Paused: nothing draws, only the device's own notice can start the recovery.
            old.watch().pretend_lost(code);
            wait_for(&changes, "word that plans must be bound again");
            let after = viewer.target(OutputEncoding::Rec709);
            assert_ne!(after.device, before.device);
            assert_ne!(after.surface, before.surface);
            assert_eq!((after.width, after.height), (64, 48));
            assert_eq!(viewer.device().id(), after.device);
            assert_eq!(viewer.device().lost(), None);
            assert_eq!(old.lost().unwrap().kind, kind);
            // The background until whoever binds plans has the picture again.
            wait_until("the background on the new device", || {
                presented_size(&viewer) == Some((64, 48))
            });
            assert_eq!(show(&viewer).unwrap().render.layers, 1);
            // Nothing of the viewer keeps the old device alive.
            let kept = Arc::downgrade(&old);
            drop(old);
            wait_until("the viewer kept its old device", || {
                kept.strong_count() == 0
            });
        }
    }

    /// Paused, whoever binds plans hasn't noticed the loss, and what it holds of the old device
    /// may be what keeps the window from getting a swap chain on the new one.
    #[test]
    fn a_new_device_is_announced_before_its_swap_chain_works() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        let inner = Arc::downgrade(&viewer.inner);
        viewer.set_on_target_change(move || {
            let inner = inner.upgrade().expect("the viewer");
            let device = inner.wanted().gpu.device.id();
            let _ = tx.send((device, inner.repairs.load(Ordering::Relaxed)));
        });
        viewer.inner.fail_chains.store(3, Ordering::Relaxed);
        let old = viewer.device();
        old.watch().pretend_lost(DXGI_ERROR_DEVICE_REMOVED);
        let (device, repairs) = wait_for(&changes, "word of the new device");
        assert_ne!(device, old.id());
        assert_eq!(repairs, 1);
        let drawable = wait_for(&changes, "word that it can be drawn on");
        assert_eq!(drawable, (device, 4));
        assert!(viewer.show_gap().is_ok());
    }

    /// Playing, the next frame's resize often works before the repair gets its turn.
    #[test]
    fn a_swap_chain_that_presents_again_is_not_replaced() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        viewer.show_gap().unwrap();
        // Holding the lock keeps the repair out until the second draw is through.
        let mut p = viewer.inner.presenter();
        p.chain
            .as_mut()
            .unwrap_or_else(|e| panic!("{e}"))
            .fail_resizes = 1;
        viewer.set_bounds(0, 0, 80, 60);
        viewer.inner.draw_gap(&mut p).unwrap_err();
        assert!(p.broken());
        viewer.inner.draw_gap(&mut p).unwrap();
        assert!(!p.broken(), "it just presented");
    }

    /// A present on a device that then fails is no sign that the repair helped.
    #[test]
    fn devices_lost_in_a_row_are_replaced_ever_more_slowly() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        viewer.set_on_target_change(move || {
            let _ = tx.send(());
        });
        for lost in 1..=3 {
            viewer
                .device()
                .watch()
                .pretend_lost(DXGI_ERROR_DEVICE_RESET);
            wait_for(&changes, "the replacement");
            wait_until("a present on it", || presented_size(&viewer).is_some());
            assert_eq!(viewer.inner.repairs.load(Ordering::Relaxed), lost);
        }
    }

    /// The picture itself may hang the GPU: the replacement hangs on it again.
    #[test]
    fn a_replacement_that_hangs_is_left_alone_for_a_while() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        let (tx, changes) = mpsc::channel();
        viewer.set_on_target_change(move || {
            let _ = tx.send(());
        });
        let first = viewer.device();
        first.watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
        wait_for(&changes, "the first replacement");
        let second = viewer.device();
        assert_ne!(second.id(), first.id());
        // Found by a draw while the device's thread sleeps (it looks around once it starts).
        std::thread::sleep(Duration::from_millis(100));
        second.watch().pretend_lost_unheard(DXGI_ERROR_DEVICE_HUNG);
        viewer.show_gap().unwrap_err();
        let mut due = None;
        wait_until("a time to replace it", || {
            due = viewer.inner.wanted().repair_after;
            due.is_some()
        });
        wait_for(&changes, "the second replacement");
        assert!(Instant::now() >= due.unwrap(), "replaced too early");
        let third = viewer.device();
        assert_ne!(third.id(), second.id());
        // Lost for another reason, the next one comes without that pause.
        third.watch().pretend_lost(DXGI_ERROR_DEVICE_RESET);
        wait_for(&changes, "the third replacement");
        assert!(viewer.show_gap().is_ok());
        assert_eq!(viewer.inner.wanted().repair_after, None);
    }

    /// Only the software renderer is there, as while a driver is being installed.
    #[test]
    fn a_lost_graphics_card_is_waited_for_before_the_software_renderer_will_do() {
        let parent = HiddenWindow::new();
        let Some(card) = warp_as_a_card() else {
            return;
        };
        let viewer = Viewer::new(Arc::clone(&card), parent.id()).expect("a viewer");
        for replaced_after in [SOFTWARE_AFTER + 1, 1] {
            viewer.inner.repairs.store(0, Ordering::Relaxed);
            let old = viewer.device();
            old.watch().pretend_lost(DXGI_ERROR_DEVICE_REMOVED);
            wait_until("the replacement", || viewer.device().id() != old.id());
            wait_until("a present on it", || presented_size(&viewer).is_some());
            assert_eq!(
                viewer.inner.repairs.load(Ordering::Relaxed),
                replaced_after,
                "from {}",
                old.adapter_name()
            );
        }
        assert!(viewer.device().is_software() && !card.is_software());
    }

    /// A driver update can take longer than any number of attempts, and nobody draws until
    /// the listener says that there is a device again.
    #[test]
    fn a_lost_device_is_replaced_however_long_it_takes() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        let (tx, changes) = mpsc::channel();
        viewer.set_on_target_change(move || {
            let _ = tx.send(());
        });
        let old = viewer.device();
        let fails = REPAIR_ATTEMPTS + 2;
        old.fail_replacements(fails);
        old.watch().pretend_lost(DXGI_ERROR_DEVICE_REMOVED);
        wait_for(&changes, "the replacement");
        assert_ne!(viewer.device().id(), old.id());
        assert_eq!(viewer.inner.repairs.load(Ordering::Relaxed), fails + 1);
    }

    #[test]
    fn a_show_on_a_lost_device_says_so() {
        let parent = HiddenWindow::new();
        let Some(viewer) = viewer(&parent) else {
            return;
        };
        viewer.set_visible(true);
        let e = {
            // The repair waits for this lock, as for any draw.
            let mut p = viewer.inner.presenter();
            viewer.device().watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
            p.gap = true;
            viewer.inner.draw_gap(&mut p).unwrap_err()
        };
        assert!(matches!(e, RenderError::DeviceLost(_)), "{e}");
        assert!(e.to_string().contains("stopped responding"), "{e}");
        wait_until("a working viewer", || viewer.show_gap().is_ok());
    }

    #[test]
    fn repairs_that_keep_failing_come_ever_more_slowly() {
        let pauses = [0, 1, 2, 3, 5, 6, u32::MAX].map(repair_pause);
        assert_eq!(pauses, [0, 1, 2, 4, 16, 16, 16].map(|n| REPAIR_PAUSE * n));
    }

    /// The UI thread waits for a drawing thread (as when the engine is dropped) without
    /// handling messages, while the viewer moves to a new device.
    #[test]
    fn drawing_threads_can_be_joined_while_the_device_is_replaced() {
        let parent = HiddenWindow::new();
        for _ in 0..4 {
            let Some(viewer) = viewer(&parent) else {
                return;
            };
            viewer.set_visible(true);
            viewer.device().watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
            let draws = std::thread::spawn({
                let viewer = Arc::clone(&viewer);
                move || (0..5).filter(|_| viewer.show_gap().is_ok()).count()
            });
            let deadline = Instant::now() + PATIENCE;
            while !draws.is_finished() {
                assert!(Instant::now() < deadline, "a draw waits for the UI thread");
                std::thread::sleep(Duration::from_millis(2));
            }
            draws.join().unwrap();
            let inner = Arc::downgrade(&viewer.inner);
            drop(viewer);
            wait_until("the viewer's thread stayed", || inner.strong_count() == 0);
        }
    }

    /// The last reference goes on a thread that draws, while the UI resizes.
    #[test]
    fn a_viewer_can_go_while_others_draw_and_resize() {
        let parent = HiddenWindow::new();
        for round in 0..6 {
            let Some(viewer) = viewer(&parent) else {
                return;
            };
            viewer.set_visible(true);
            let hwnd = viewer.window.hwnd();
            let inner = Arc::downgrade(&viewer.inner);
            let stop = Arc::new(AtomicBool::new(false));
            let draw = |gaps: bool| {
                let (viewer, stop) = (Arc::clone(&viewer), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut drawn = 0;
                    while !stop.load(Ordering::Relaxed) || drawn == 0 {
                        let result = if gaps {
                            viewer.show_gap()
                        } else {
                            show(&viewer)
                        };
                        // Resized since the plan was bound: the next one fits.
                        if !matches!(result, Err(RenderError::TargetChanged)) {
                            result.expect("a draw while the viewer resizes");
                        }
                        drawn += 1;
                    }
                })
            };
            let threads = [draw(false), draw(true)];
            for i in 0..10 {
                viewer.set_bounds(i, i, 64 + 8 * i as u32, 48);
                pump();
            }
            if round % 2 == 0 {
                // The UI's reference goes first: the window closes through its message queue.
                drop(viewer);
                stop.store(true, Ordering::Relaxed);
            } else {
                stop.store(true, Ordering::Relaxed);
                wait_until("the drawing threads", || {
                    threads.iter().all(|t| t.is_finished())
                });
                drop(viewer);
            }
            for t in threads {
                wait_until("a drawing thread", || t.is_finished());
                t.join().unwrap();
            }
            // SAFETY: plain query.
            wait_until("the window stayed", || {
                !unsafe { IsWindow(Some(hwnd)) }.as_bool()
            });
            wait_until("the viewer's thread stayed", || inner.strong_count() == 0);
        }
    }
}
