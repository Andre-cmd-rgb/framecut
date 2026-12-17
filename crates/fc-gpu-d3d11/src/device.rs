//! Device creation and adapter choice.

use std::fmt;
use std::sync::Arc;

use fc_media::{GpuApi, GpuDevice};
use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    DXGI_GPU_PREFERENCE_MINIMUM_POWER, IDXGIAdapter1, IDXGIFactory6,
};
use windows::core::Interface;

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
            .field("feature_level", &format_args!("{:#x}", self.feature_level.0))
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

impl D3d11Device {
    pub fn new(preference: AdapterPreference) -> windows::core::Result<Arc<D3d11Device>> {
        // SAFETY: standard factory and device creation with out-parameters.
        unsafe {
            let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let gpu_pref: DXGI_GPU_PREFERENCE = match preference {
                AdapterPreference::MinimumPower => DXGI_GPU_PREFERENCE_MINIMUM_POWER,
                AdapterPreference::HighPerformance => DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            };
            let adapter: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, gpu_pref)?;
            let desc = adapter.GetDesc1()?;
            let name_len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            let adapter_name = String::from_utf16_lossy(&desc.Description[..name_len]);

            let create = |flags| {
                let mut device = None;
                let mut context = None;
                let mut level = D3D_FEATURE_LEVEL::default();
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut level),
                    Some(&mut context),
                )
                .map(|()| (device, context, level))
            };
            // Adapters without video decoding (a basic display driver, some virtual GPUs)
            // still render; decoders then fall back to software.
            let with_video = create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT);
            let video = with_video.is_ok();
            let (device, context, level) = match with_video {
                Ok(created) => created,
                Err(_) => create(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?,
            };
            let (Some(device), Some(context)) = (device, context) else {
                return Err(windows::core::Error::from(E_POINTER));
            };
            // Decoders run on their own threads; let D3D11 serialize the immediate context.
            let multithread: ID3D11Multithread = context.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            Ok(Arc::new(D3d11Device { device, context, multithread, adapter: adapter_name, feature_level: level, video }))
        }
    }

    /// The adapter's name, for traces and the status bar.
    pub fn adapter_name(&self) -> &str {
        &self.adapter
    }

    /// Whether the device was created with video decoding support. Without it, hardware
    /// decoders can't share the device and decode in software.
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

impl GpuDevice for D3d11Device {
    fn api(&self) -> GpuApi {
        GpuApi::D3D11
    }

    fn native_handle(&self) -> *mut std::ffi::c_void {
        self.device.as_raw()
    }
}
