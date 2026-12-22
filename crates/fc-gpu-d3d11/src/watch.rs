//! What happens to a device on the GPU's own time: it finishes submitted work, and it can be
//! lost.
//!
//! One thread per device (`framecut-gpu`) sleeps on one event until either happens. It lets
//! go of the decoded frames a finished submission was reading, and tells whoever asked when
//! the device is gone, also while nothing is drawn. It starts with the first frame held or
//! the first listener, so devices for export and thumbnails never have one. Nothing polls.
//!
//! The thread is never joined: the last reference to a device may go on the UI thread. It
//! ends by itself once the device is dropped.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use fc_media::{DeviceLoss, DeviceLossKind};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_FENCE_FLAG_NONE, ID3D11Device, ID3D11Device4, ID3D11Device5, ID3D11DeviceContext,
    ID3D11DeviceContext4, ID3D11Fence,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_DRIVER_INTERNAL_ERROR,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::core::{HRESULT, Interface, PCWSTR};

use crate::device::ContextLock;
use crate::renderer::Held;

/// Told once, on the device's thread, that it is gone. Must not wait for anything.
type LossListener = Box<dyn FnOnce(DeviceLoss) + Send>;

/// An auto-reset event.
struct Event(HANDLE);

// SAFETY: an event handle can be used from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    fn new() -> windows::core::Result<Event> {
        // SAFETY: an unnamed event with default security.
        Ok(Event(unsafe {
            CreateEventW(None, false, false, PCWSTR::null())?
        }))
    }

    fn set(&self) {
        // SAFETY: our own live event.
        let _ = unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: created by `new`, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// The device's fence: the GPU raises it to a submission's number when that is done.
struct Fence {
    fence: ID3D11Fence,
    context: ID3D11DeviceContext4,
}

impl Fence {
    fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> windows::core::Result<Fence> {
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: a plain creation call with an out-parameter.
        unsafe {
            device
                .cast::<ID3D11Device5>()?
                .CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)?;
        }
        Ok(Fence {
            fence: fence.ok_or_else(windows::core::Error::empty)?,
            context: context.cast()?,
        })
    }

    /// Raises the fence to `value` after everything recorded so far, and has `event` set when
    /// the GPU gets there.
    fn arm(&self, value: u64, event: &Event) -> windows::core::Result<()> {
        // SAFETY: our own fence and event; the caller holds the context lock.
        unsafe {
            self.context.Signal(&self.fence, value)?;
            self.fence.SetEventOnCompletion(value, event.0)
        }
    }
}

#[derive(Default)]
struct State {
    /// The last submission that held frames.
    submitted: u64,
    /// Frames the GPU may still read, with their submission, oldest first.
    held: VecDeque<(u64, Held)>,
    listeners: Vec<LossListener>,
    /// The thread was started.
    running: bool,
    /// The device was dropped.
    closing: bool,
}

struct Shared {
    device: ID3D11Device,
    /// Set by the fence, by Direct3D when the device is removed, and by us.
    event: Event,
    fence: Option<Fence>,
    /// Direct3D sets `event` when the device is removed, under this registration.
    removal: OnceLock<(ID3D11Device4, u32)>,
    /// The first reason seen.
    loss: OnceLock<DeviceLoss>,
    /// Held for a few instructions. Frames are dropped and listeners called outside it.
    state: Mutex<State>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Some((device, cookie)) = self.removal.get() {
            // SAFETY: registered by `register_removal`; the event is still open.
            unsafe { device.UnregisterDeviceRemoved(*cookie) };
        }
    }
}

/// A device's watch: see the module docs.
pub(crate) struct Watch(Arc<Shared>);

/// The kind of loss an error code reports, if it reports one.
fn loss_kind(code: HRESULT) -> Option<DeviceLossKind> {
    Some(match code {
        DXGI_ERROR_DEVICE_REMOVED => DeviceLossKind::Removed,
        DXGI_ERROR_DEVICE_HUNG => DeviceLossKind::Hung,
        DXGI_ERROR_DEVICE_RESET => DeviceLossKind::Reset,
        DXGI_ERROR_DRIVER_INTERNAL_ERROR => DeviceLossKind::Driver,
        _ => return None,
    })
}

impl Watch {
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> windows::core::Result<Watch> {
        // Drivers older than WDDM 2.0 have no fences. Frames then aren't held past their
        // draw: Direct3D still orders a decoder's writes after it, the decoder only can't
        // tell that its next surface is busy.
        let fence = Fence::new(device, context)
            .map_err(|e| log::info!("no Direct3D 11 fences on this driver ({e})"))
            .ok();
        Ok(Watch(Arc::new(Shared {
            device: device.clone(),
            event: Event::new()?,
            fence,
            removal: OnceLock::new(),
            loss: OnceLock::new(),
            state: Mutex::default(),
        })))
    }

    /// Keeps `frames` until the GPU has done everything recorded on the context so far. Call
    /// it after recording the draws that read them and before what submits those (a flush or
    /// present).
    pub(crate) fn hold(&self, _context: &ContextLock<'_>, frames: impl Iterator<Item = Held>) {
        let shared = &self.0;
        let Some(fence) = &shared.fence else { return };
        let value = {
            let mut s = shared.lock();
            let value = s.submitted + 1;
            let before = s.held.len();
            s.held.extend(frames.map(|f| (value, f)));
            if s.held.len() == before {
                return;
            }
            s.submitted = value;
            value
        };
        let armed = fence.arm(value, &shared.event).is_ok() && self.start();
        // Looked at after adding them: a thread that saw the loss before that won't look again.
        if !armed || shared.loss.get().is_some() {
            // Nothing will say when these are done.
            shared.release(value, &mut Vec::new());
        }
    }

    /// Frames held for the GPU now.
    pub(crate) fn held(&self) -> usize {
        self.0.lock().held.len()
    }

    /// Tells `listener` when the device is lost, at once if it already is.
    pub(crate) fn on_loss(&self, listener: impl FnOnce(DeviceLoss) + Send + 'static) {
        self.0.lock().listeners.push(Box::new(listener));
        self.0.register_removal();
        // A thread that already sleeps looks at the device again.
        if self.start() {
            self.0.event.set();
        } else {
            log::warn!("a lost graphics device will only be noticed when it is used");
        }
    }

    /// Why the device is lost, asking Direct3D.
    pub(crate) fn lost(&self) -> Option<DeviceLoss> {
        self.0.lost()
    }

    /// The loss `error` is about: by what Direct3D says about the device, or by the error's
    /// own code.
    pub(crate) fn loss_behind(&self, error: &windows::core::Error) -> Option<DeviceLoss> {
        self.lost()
            .or_else(|| loss_kind(error.code()).map(|kind| self.0.mark_lost(kind, error.code())))
    }

    /// Submissions so far that held frames.
    #[cfg(test)]
    pub(crate) fn submissions(&self) -> u64 {
        self.0.lock().submitted
    }

    #[cfg(test)]
    pub(crate) fn has_fence(&self) -> bool {
        self.0.fence.is_some()
    }

    /// Makes the device count as lost for `code`, as if Direct3D had said so.
    #[cfg(test)]
    pub(crate) fn pretend_lost(&self, code: HRESULT) -> DeviceLoss {
        self.0
            .mark_lost(loss_kind(code).unwrap_or(DeviceLossKind::Other), code)
    }

    /// [`Watch::pretend_lost`] before the device's thread has heard: for a draw to find.
    #[cfg(test)]
    pub(crate) fn pretend_lost_unheard(&self, code: HRESULT) {
        let kind = loss_kind(code).unwrap_or(DeviceLossKind::Other);
        let _ = self.0.loss.set(DeviceLoss { kind, code: code.0 });
    }

    /// Starts the thread unless it runs. Returns whether it does.
    fn start(&self) -> bool {
        let mut s = self.0.lock();
        if !s.running {
            let shared = Arc::clone(&self.0);
            let spawned = std::thread::Builder::new()
                .name("framecut-gpu".into())
                .spawn(move || run(&shared));
            match spawned {
                Ok(_) => s.running = true,
                Err(e) => log::warn!("cannot start the GPU watch thread: {e}"),
            }
        }
        s.running
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let (held, listeners) = {
            let mut s = self.0.lock();
            s.closing = true;
            (
                std::mem::take(&mut s.held),
                std::mem::take(&mut s.listeners),
            )
        };
        self.0.event.set();
        drop((held, listeners));
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets go of the frames of submissions up to `done`. They pass through `buffer`, to be
    /// dropped outside the lock (that may wake a decoder or free its surfaces).
    fn release(&self, done: u64, buffer: &mut Vec<Held>) {
        {
            let mut s = self.lock();
            let n = s.held.partition_point(|(value, _)| *value <= done);
            buffer.extend(s.held.drain(..n).map(|(_, frame)| frame));
        }
        buffer.clear();
    }

    fn register_removal(&self) {
        if self.removal.get().is_some() {
            return;
        }
        // SAFETY: the event outlives the registration (`Drop` ends it first).
        let registered = self.device.cast::<ID3D11Device4>().and_then(|d| unsafe {
            let cookie = d.RegisterDeviceRemovedEvent(self.event.0)?;
            Ok((d, cookie))
        });
        match registered {
            Ok(r) => {
                if let Err((device, cookie)) = self.removal.set(r) {
                    // Two threads registered at once.
                    // SAFETY: registered above.
                    unsafe { device.UnregisterDeviceRemoved(cookie) };
                }
            }
            Err(e) => log::info!("no notice of a graphics device lost while idle ({e})"),
        }
    }

    fn lost(&self) -> Option<DeviceLoss> {
        if let Some(loss) = self.loss.get() {
            return Some(*loss);
        }
        // SAFETY: plain query on a live device.
        let code = unsafe { self.device.GetDeviceRemovedReason() }
            .err()?
            .code();
        Some(self.mark_lost(loss_kind(code).unwrap_or(DeviceLossKind::Other), code))
    }

    fn mark_lost(&self, kind: DeviceLossKind, code: HRESULT) -> DeviceLoss {
        let loss = *self.loss.get_or_init(|| {
            let loss = DeviceLoss { kind, code: code.0 };
            log::error!("Direct3D 11 device lost: {loss}");
            loss
        });
        self.event.set();
        loss
    }
}

/// The device's thread.
fn run(shared: &Shared) {
    let mut finished = Vec::new();
    loop {
        if shared.lock().closing {
            return;
        }
        let loss = shared.lost();
        let done = match (&shared.fence, loss) {
            // A lost device reads nothing anymore, whatever its fence says.
            (_, Some(_)) => u64::MAX,
            // SAFETY: plain query.
            (Some(f), None) => unsafe { f.fence.GetCompletedValue() },
            (None, None) => 0,
        };
        shared.release(done, &mut finished);
        if let Some(loss) = loss {
            let listeners = std::mem::take(&mut shared.lock().listeners);
            for told in listeners {
                told(loss);
            }
        }
        // SAFETY: waiting for our own live event.
        if unsafe { WaitForSingleObject(shared.event.0, INFINITE) } == WAIT_FAILED {
            // Can't happen with a live event. The next frame held starts another thread.
            log::error!("the GPU watch thread cannot wait");
            shared.lock().running = false;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use fc_media::FrameData;
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_INVALID_CALL;

    use super::*;
    use crate::renderer::RenderError;
    use crate::testing::{PATIENCE, Tracked, skipped, warp};

    /// Holds a frame for the work recorded so far; the receiver hears when it is let go.
    fn hold(dev: &crate::D3d11Device) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel();
        let frame = Held::Data(FrameData::Gpu(Arc::new(Tracked(tx))));
        let context = dev.lock_context();
        dev.watch().hold(&context, std::iter::once(frame));
        rx
    }

    #[test]
    fn frames_are_let_go_when_the_gpu_is_done_with_them() {
        let Some(dev) = warp() else { return };
        if !dev.watch().has_fence() {
            let let_go = hold(&dev);
            assert!(let_go.try_recv().is_ok(), "without fences nothing is held");
            return skipped("completion: no fences here");
        }
        for _ in 0..3 {
            let first = hold(&dev);
            let second = hold(&dev);
            // SAFETY: submitting recorded work.
            unsafe { dev.context.Flush() };
            // Nothing draws again and nothing asks: the GPU's completion alone does it.
            first.recv_timeout(PATIENCE).expect("the first submission");
            second
                .recv_timeout(PATIENCE)
                .expect("the second submission");
            assert_eq!(dev.frames_held(), 0);
        }
    }

    #[test]
    fn a_loss_lets_frames_go_and_tells_whoever_asked_once() {
        let Some(dev) = warp() else { return };
        let (tx, told) = mpsc::channel();
        dev.watch().on_loss({
            let tx = tx.clone();
            move |loss| tx.send(loss).unwrap()
        });
        assert_eq!(dev.lost(), None);
        // Never submitted: only the loss can end its wait.
        let frame = hold(&dev);
        // Idle, then lost: nothing uses the device in between.
        let loss = dev.watch().pretend_lost(DXGI_ERROR_DEVICE_HUNG);
        assert_eq!(told.recv_timeout(PATIENCE), Ok(loss));
        frame.recv_timeout(PATIENCE).expect("the held frame");
        // Drawn by a thread that hadn't heard yet: nothing else would let these go.
        for _ in 0..3 {
            assert_eq!(hold(&dev).try_recv(), Ok(()), "held on a lost device");
        }
        assert_eq!(loss.kind, DeviceLossKind::Hung);
        assert_eq!(dev.lost(), Some(loss));

        // The first reason stays, and another listener hears at once.
        let later = dev.watch().pretend_lost(DXGI_ERROR_DEVICE_RESET);
        assert_eq!(later, loss);
        dev.watch().on_loss(move |loss| tx.send(loss).unwrap());
        assert_eq!(told.recv_timeout(PATIENCE), Ok(loss));
        assert!(told.recv_timeout(Duration::from_millis(50)).is_err());
    }

    #[test]
    fn errors_that_mean_a_lost_device_say_so() {
        let Some(dev) = warp() else { return };
        // An ordinary failure on a healthy device stays what it is.
        let e = dev.classify(RenderError::Device(DXGI_ERROR_INVALID_CALL.into()));
        assert!(matches!(e, RenderError::Device(_)), "{e}");
        assert_eq!(dev.lost(), None);
        // A call can report the loss before the device does.
        let e = dev.classify(RenderError::Device(DXGI_ERROR_DEVICE_REMOVED.into()));
        let RenderError::DeviceLost(loss) = e else {
            panic!("{e}")
        };
        assert_eq!(loss.kind, DeviceLossKind::Removed);
        // From then on anything that fails on it fails for that reason.
        let e = dev.classify(RenderError::Unsupported("a view".into()));
        assert!(matches!(e, RenderError::DeviceLost(l) if l == loss), "{e}");
        let e = dev.classify(RenderError::TargetChanged);
        assert!(matches!(e, RenderError::TargetChanged), "{e}");
    }

    #[test]
    fn the_thread_ends_with_its_device() {
        let Some(dev) = warp() else { return };
        dev.watch().on_loss(|_| {});
        let shared = Arc::downgrade(&dev.watch().0);
        drop(dev);
        crate::testing::wait_until("the watch thread kept its device", || {
            shared.strong_count() == 0
        });
    }
}
