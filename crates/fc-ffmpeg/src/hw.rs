//! Hardware decode devices.
//!
//! The candidate list is in preference order. Devices that don't exist on this OS or GPU fail
//! to open and are skipped, so the same list works everywhere. A device opening is not proof
//! that a stream decodes in hardware: the session checks the first decoded frame.

use std::os::raw::c_void;
use std::ptr;

use ffmpeg_next::ffi;

/// Hardware device kinds Framecut knows how to consume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HwDeviceKind {
    /// Windows. Returns `ID3D11Texture2D` array slices.
    D3D11va,
    /// macOS. Returns `CVPixelBuffer`s.
    VideoToolbox,
    /// Linux. Returns VA surfaces, exportable as DMA-BUF.
    Vaapi,
}

impl HwDeviceKind {
    pub const PREFERENCE: [HwDeviceKind; 3] = [
        HwDeviceKind::D3D11va,
        HwDeviceKind::VideoToolbox,
        HwDeviceKind::Vaapi,
    ];

    pub fn name(self) -> &'static str {
        match self {
            HwDeviceKind::D3D11va => "d3d11va",
            HwDeviceKind::VideoToolbox => "videotoolbox",
            HwDeviceKind::Vaapi => "vaapi",
        }
    }

    pub(crate) fn device_type(self) -> ffi::AVHWDeviceType {
        match self {
            HwDeviceKind::D3D11va => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            HwDeviceKind::VideoToolbox => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            HwDeviceKind::Vaapi => ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
        }
    }

    pub(crate) fn pixel_format(self) -> ffi::AVPixelFormat {
        match self {
            HwDeviceKind::D3D11va => ffi::AVPixelFormat::AV_PIX_FMT_D3D11,
            HwDeviceKind::VideoToolbox => ffi::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            HwDeviceKind::Vaapi => ffi::AVPixelFormat::AV_PIX_FMT_VAAPI,
        }
    }

    pub(crate) fn from_pixel_format(fmt: i32) -> Option<HwDeviceKind> {
        HwDeviceKind::PREFERENCE
            .into_iter()
            .find(|k| k.pixel_format() as i32 == fmt)
    }
}

/// A reference to an FFmpeg hardware device context.
pub(crate) struct HwDevice {
    pub kind: HwDeviceKind,
    pub buf: *mut ffi::AVBufferRef,
}

// SAFETY: AVBufferRef is reference counted with atomic counts; the device contexts used here
// are thread-safe for decoding.
unsafe impl Send for HwDevice {}

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { ffi::av_buffer_unref(&mut self.buf) };
    }
}

impl HwDevice {
    pub fn open(kind: HwDeviceKind) -> Option<HwDevice> {
        let mut buf = ptr::null_mut();
        // SAFETY: out-parameter call; null device string and options pick the default adapter.
        let r = unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut buf,
                kind.device_type(),
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        };
        (r >= 0 && !buf.is_null()).then_some(HwDevice { kind, buf })
    }

    /// Decodes on a device the renderer owns, so frames can be sampled without copies.
    /// Returns `None` for device APIs this build can't share yet.
    pub fn from_shared(device: &dyn fc_media::GpuDevice) -> Option<HwDevice> {
        let native = device.native_handle();
        if native.is_null() {
            return None;
        }
        match device.api() {
            #[cfg(windows)]
            fc_media::GpuApi::D3D11 => shared_d3d11(native),
            _ => None,
        }
    }
}

/// FFmpeg's D3D11VA device context wrapped around the renderer's `ID3D11Device`.
///
/// FFmpeg's hardware context headers differ per platform, so this one function is Windows
/// only. Equivalents for VideoToolbox and Vulkan go next to it when those ports start.
#[cfg(windows)]
fn shared_d3d11(native: *mut c_void) -> Option<HwDevice> {
    const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
    const D3D11_BIND_DECODER: u32 = 0x200;
    // SAFETY: `native` is a live ID3D11Device. FFmpeg releases `device` when the context is
    // freed, so it gets its own reference (IUnknown::AddRef is vtable slot 1).
    unsafe {
        let mut buf = ffi::av_hwdevice_ctx_alloc(HwDeviceKind::D3D11va.device_type());
        if buf.is_null() {
            return None;
        }
        let devctx = (*buf).data as *mut ffi::AVHWDeviceContext;
        let d3d = (*devctx).hwctx as *mut ffi::AVD3D11VADeviceContext;
        let vtable = *(native as *const *const unsafe extern "system" fn(*mut c_void) -> u32);
        (*vtable.add(1))(native);
        (*d3d).device = native as *mut ffi::ID3D11Device;
        // Shader-readable decoder textures: the renderer samples them directly.
        (*d3d).BindFlags = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;
        if ffi::av_hwdevice_ctx_init(buf) < 0 {
            ffi::av_buffer_unref(&mut buf);
            return None;
        }
        Some(HwDevice { kind: HwDeviceKind::D3D11va, buf })
    }
}

/// Whether `codec` can decode through a device of `kind`.
pub(crate) fn codec_supports(codec: *const ffi::AVCodec, kind: HwDeviceKind) -> bool {
    let mut i = 0;
    loop {
        // SAFETY: iterating hardware configs of a valid codec until null.
        let cfg = unsafe { ffi::avcodec_get_hw_config(codec, i) };
        if cfg.is_null() {
            return false;
        }
        let cfg = unsafe { &*cfg };
        if cfg.device_type == kind.device_type()
            && cfg.methods & ffi::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
        {
            return true;
        }
        i += 1;
    }
}

/// Device kinds that open on this machine. Opening devices costs a few milliseconds; callers
/// cache the result by driver version.
pub fn available_device_kinds() -> Vec<HwDeviceKind> {
    crate::init();
    HwDeviceKind::PREFERENCE
        .into_iter()
        .filter(|k| HwDevice::open(*k).is_some())
        .collect()
}

/// `get_format` callback: picks the hardware format stored in `opaque`, or falls back to the
/// first software format when the decoder doesn't offer it (for example HEVC 4:2:2 on GPUs
/// without that profile).
pub(crate) unsafe extern "C" fn get_format(
    ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    // SAFETY: FFmpeg passes a valid context and a list terminated by AV_PIX_FMT_NONE.
    unsafe {
        let wanted = (*ctx).opaque as isize as i32;
        let mut first_sw = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        let mut p = formats;
        while *p != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p as i32 == wanted {
                return *p;
            }
            let desc = ffi::av_pix_fmt_desc_get(*p);
            let is_hw = !desc.is_null() && (*desc).flags & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0;
            if !is_hw && first_sw == ffi::AVPixelFormat::AV_PIX_FMT_NONE {
                first_sw = *p;
            }
            p = p.add(1);
        }
        first_sw
    }
}

pub(crate) fn opaque_for(kind: HwDeviceKind) -> *mut c_void {
    kind.pixel_format() as i32 as isize as *mut c_void
}
