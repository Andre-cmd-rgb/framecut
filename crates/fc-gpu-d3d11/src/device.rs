//! Device creation and adapter choice.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use fc_media::{DeviceLoss, GpuApi, GpuDevice};
use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE,
    DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE, DXGI_GPU_PREFERENCE_MINIMUM_POWER, IDXGIAdapter,
    IDXGIAdapter1, IDXGIFactory6,
};
use windows::core::Interface;

use crate::renderer::RenderError;
use crate::watch::Watch;

/// Which GPU to use on machines with more than one. Comes from the power profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterPreference {
    /// The integrated GPU where there is one: the default in every power state.
    MinimumPower,
    /// The fastest GPU, for jobs that measurably benefit when plugged in.
    HighPerformance,
}

/// The Direct3D 11 device shared by decoders and the renderer.
pub struct D3d11Device {
    pub(crate) device: ID3D11Device,
    pub(crate) context: ID3D11DeviceContext,
    multithread: ID3D11Multithread,
    adapter: String,
    feature_level: D3D_FEATURE_LEVEL,
    video: bool,
    software: bool,
    id: u64,
    origin: Origin,
    watch: Watch,
    /// Replacements to fail, for tests.
    #[cfg(test)]
    fail_replacements: std::sync::atomic::AtomicU32,
}

/// How a device was made, to make another like it ([`D3d11Device::replacement`]).
#[derive(Debug, Clone, Copy)]
enum Origin {
    Adapter {
        preference: AdapterPreference,
        want_video: bool,
    },
    #[cfg(test)]
    Warp,
}

// SAFETY: the device is free-threaded and multithread protection is enabled on the
// immediate context, so D3D11 serializes calls from different threads. Sequences of calls
// that depend on pipeline state hold `lock_context`.
unsafe impl Send for D3d11Device {}
unsafe impl Sync for D3d11Device {}

impl fmt::Debug for D3d11Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("D3d11Device")
            .field("adapter", &self.adapter)
            .field(
                "feature_level",
                &format_args!("{:#x}", self.feature_level.0),
            )
            .field("video", &self.video)
            .finish()
    }
}

/// Holds the immediate context's multithread lock (recursive), so a sequence of calls runs
/// without another thread's calls in between.
pub(crate) struct ContextLock<'a>(&'a ID3D11Multithread);

impl Drop for ContextLock<'_> {
    fn drop(&mut self) {
        // SAFETY: paired with the `Enter` in `lock_context`.
        unsafe { self.0.Leave() };
    }
}

type Created = (ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL);

/// `D3D11CreateDevice` on `adapter` (or the driver type's own when `None`) at feature level
/// 11.1 or 11.0.
fn create_device(
    adapter: Option<&IDXGIAdapter>,
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> windows::core::Result<Created> {
    let mut device = None;
    let mut context = None;
    let mut level = D3D_FEATURE_LEVEL::default();
    // SAFETY: standard device creation with out-parameters.
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver,
            HMODULE::default(),
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )?
    };
    match (device, context) {
        (Some(device), Some(context)) => Ok((device, context, level)),
        _ => Err(windows::core::Error::from(E_POINTER)),
    }
}

impl D3d11Device {
    /// A device on the adapter `preference` picks, with video decoding support when the
    /// adapter offers it (see [`D3d11Device::supports_video`]).
    pub fn new(preference: AdapterPreference) -> windows::core::Result<Arc<D3d11Device>> {
        Self::on_adapter(preference, true)
    }

    /// A device without video decoding support, like the one [`D3d11Device::new`] falls back
    /// to on adapters that can't decode video. For tests: decoders must neither decode on it
    /// nor hand it textures of another device.
    pub fn without_video(preference: AdapterPreference) -> windows::core::Result<Arc<D3d11Device>> {
        Self::on_adapter(preference, false)
    }

    fn on_adapter(
        preference: AdapterPreference,
        want_video: bool,
    ) -> windows::core::Result<Arc<D3d11Device>> {
        // SAFETY: factory creation and adapter enumeration with out-parameters.
        let (adapter, adapter_name, software) = unsafe {
            let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let gpu_pref: DXGI_GPU_PREFERENCE = match preference {
                AdapterPreference::MinimumPower => DXGI_GPU_PREFERENCE_MINIMUM_POWER,
                AdapterPreference::HighPerformance => DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            };
            let adapter: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, gpu_pref)?;
            let desc = adapter.GetDesc1()?;
            let name_len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            (
                adapter.cast::<IDXGIAdapter>()?,
                String::from_utf16_lossy(&desc.Description[..name_len]),
                desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
            )
        };
        let create = |flags| create_device(Some(&adapter), D3D_DRIVER_TYPE_UNKNOWN, flags);
        // Adapters without video decoding (a basic display driver, some virtual GPUs) still
        // render. Decoders then can't use this device: they decode on their own and deliver
        // CPU frames, since the renderer must never be handed another device's textures.
        let with_video = want_video
            .then(|| create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT));
        let (created, video) = match with_video {
            Some(Ok(created)) => (created, true),
            Some(Err(e)) => {
                log_no_video_once(&adapter_name, &e);
                (create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?, false)
            }
            None => (create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?, false),
        };
        let origin = Origin::Adapter {
            preference,
            want_video,
        };
        Self::wrap(created, adapter_name, video, software, origin)
    }

    /// A device on WARP, Direct3D's CPU rasterizer, which every Windows machine has: for
    /// tests that need real Direct3D objects but no GPU (see `testing::warp`).
    #[cfg(test)]
    pub(crate) fn warp() -> windows::core::Result<Arc<D3d11Device>> {
        Self::warp_named("WARP", true)
    }

    /// A device on WARP that passes for one on a graphics card (`software` false) or not.
    #[cfg(test)]
    pub(crate) fn warp_named(
        name: &str,
        software: bool,
    ) -> windows::core::Result<Arc<D3d11Device>> {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
        let created = create_device(None, D3D_DRIVER_TYPE_WARP, D3D11_CREATE_DEVICE_BGRA_SUPPORT)?;
        Self::wrap(created, name.into(), false, software, Origin::Warp)
    }

    /// WARP again, as Direct3D 11 on top of a Direct3D 12 device, which can be removed on
    /// purpose: `ID3D12Device5::RemoveDevice`. Direct3D 11 has nothing like it.
    #[cfg(test)]
    pub(crate) fn removable() -> windows::core::Result<(
        Arc<D3d11Device>,
        windows::Win32::Graphics::Direct3D12::ID3D12Device5,
    )> {
        use windows::Win32::Graphics::Direct3D11on12::D3D11On12CreateDevice;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12CreateDevice,
            ID3D12CommandQueue, ID3D12Device5,
        };
        use windows::Win32::Graphics::Dxgi::IDXGIFactory4;
        use windows::core::IUnknown;
        let mut below: Option<ID3D12Device5> = None;
        let (mut device, mut context) = (None, None);
        let mut level = D3D_FEATURE_LEVEL::default();
        // SAFETY: standard device and queue creation with out-parameters.
        let below = unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let warp: IDXGIAdapter = factory.EnumWarpAdapter()?;
            D3D12CreateDevice(&warp, D3D_FEATURE_LEVEL_11_0, &mut below)?;
            let below = below.ok_or_else(windows::core::Error::empty)?;
            let queue: ID3D12CommandQueue =
                below.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
            D3D11On12CreateDevice(
                &below,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT.0,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                Some(&[Some(queue.cast::<IUnknown>()?)]),
                0,
                Some(&mut device),
                Some(&mut context),
                Some(&mut level),
            )?;
            below
        };
        let (Some(device), Some(context)) = (device, context) else {
            return Err(E_POINTER.into());
        };
        let created = (device, context, level);
        let name = "WARP on Direct3D 12".into();
        let top = Self::wrap(created, name, false, true, Origin::Warp)?;
        Ok((top, below))
    }

    fn wrap(
        (device, context, level): Created,
        adapter: String,
        video: bool,
        software: bool,
        origin: Origin,
    ) -> windows::core::Result<Arc<D3d11Device>> {
        // Decoders run on their own threads; let D3D11 serialize the immediate context.
        let multithread: ID3D11Multithread = context.cast()?;
        // SAFETY: plain setter on a live context.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let watch = Watch::new(&device, &context)?;
        Ok(Arc::new(D3d11Device {
            device,
            context,
            multithread,
            adapter,
            feature_level: level,
            video,
            software,
            id,
            origin,
            watch,
            #[cfg(test)]
            fail_replacements: Default::default(),
        }))
    }

    /// The adapter's name, for traces and the status bar.
    pub fn adapter_name(&self) -> &str {
        &self.adapter
    }

    /// Whether the adapter is Windows' software renderer (WARP): no graphics card, or none now.
    pub fn is_software(&self) -> bool {
        self.software
    }

    /// Identifies this device within the process (never 0, never reused): a frame plan's
    /// `Target::device`, since uploaded titles, LUTs and imported views belong to one device.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Why the device stopped working, if it did (removed, reset, hung or a driver error).
    /// Everything made on it is then useless: release it and make a
    /// [replacement](D3d11Device::replacement).
    pub fn lost(&self) -> Option<DeviceLoss> {
        self.watch.lost()
    }

    /// A new device made as this one was, for when it is lost. The adapter is chosen again: a
    /// machine whose graphics card went away continues on another, or on Windows' software
    /// renderer ([`D3d11Device::is_software`]), which may be all there is while a driver is
    /// being installed. Fails while there is none, so try again a little later.
    pub fn replacement(&self) -> windows::core::Result<Arc<D3d11Device>> {
        #[cfg(test)]
        if (self.fail_replacements)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(windows::Win32::Graphics::Dxgi::DXGI_ERROR_NOT_CURRENTLY_AVAILABLE.into());
        }
        match self.origin {
            Origin::Adapter {
                preference,
                want_video,
            } => Self::on_adapter(preference, want_video),
            #[cfg(test)]
            Origin::Warp => Self::warp(),
        }
    }

    /// Has the next `n` calls of [`D3d11Device::replacement`] fail.
    #[cfg(test)]
    pub(crate) fn fail_replacements(&self, n: u32) {
        self.fail_replacements.store(n, Ordering::Relaxed);
    }

    /// Frames kept until the GPU has read them, for tests and leak checks.
    pub fn frames_held(&self) -> usize {
        self.watch.held()
    }

    /// `error` as [`RenderError::DeviceLost`] when the device being gone is behind it.
    pub(crate) fn classify(&self, error: RenderError) -> RenderError {
        let loss = match &error {
            RenderError::Device(e) => self.watch.loss_behind(e),
            // Creation calls that failed on a lost device can surface as these.
            RenderError::Unsupported(_) => self.watch.lost(),
            RenderError::Params(_) | RenderError::TargetChanged | RenderError::DeviceLost(_) => {
                None
            }
        };
        loss.map_or(error, RenderError::DeviceLost)
    }

    pub(crate) fn watch(&self) -> &Watch {
        &self.watch
    }

    /// Whether the device was created with video decoding support. Without it, hardware
    /// decoders can't share the device: they decode on a device of their own with frames
    /// copied to CPU memory, or in software.
    pub fn supports_video(&self) -> bool {
        self.video
    }

    /// Keeps other threads (decoders, other renderers) off the immediate context while a
    /// sequence of calls sets pipeline state and draws.
    pub(crate) fn lock_context(&self) -> ContextLock<'_> {
        // SAFETY: `Enter` is recursive and paired with `Leave` when the guard drops.
        unsafe { self.multithread.Enter() };
        ContextLock(&self.multithread)
    }

    pub fn raw_device(&self) -> &ID3D11Device {
        &self.device
    }
}

/// Says once per process that devices come without video support, and why. Every renderer
/// on the adapter falls back the same way, so once is enough.
fn log_no_video_once(adapter: &str, error: &windows::core::Error) {
    static LOGGED: AtomicBool = AtomicBool::new(false);
    if !LOGGED.swap(true, Ordering::Relaxed) {
        log::warn!(
            "{adapter} has no Direct3D 11 video support ({error}); \
             video decodes on a separate device or in software, with frames copied to memory"
        );
    }
}

// SAFETY: the handle is this object's own `ID3D11Device`, alive as long as it is.
unsafe impl GpuDevice for D3d11Device {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }

    fn native_handle(&self) -> *mut std::ffi::c_void {
        self.device.as_raw()
    }

    fn lost(&self) -> Option<DeviceLoss> {
        D3d11Device::lost(self)
    }
}
