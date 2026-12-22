//! Hardware decode devices.
//!
//! The candidate list is in preference order. Devices that don't exist on this OS or GPU fail
//! to open and are skipped, so the same list works everywhere. A device opening is not proof
//! that a stream decodes in hardware: the session checks the first decoded frame, and
//! [`remember_rejected`] records formats the GPU turned down, so later sessions on the same
//! device go straight to software instead of creating a hardware decoder just to fail.

use std::collections::HashSet;
use std::ptr;
use std::sync::{Mutex, OnceLock};

use ffmpeg_next::ffi;

use crate::damage::PacketTag;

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

    /// The renderer device API this kind decodes onto, when the renderer's device can be
    /// shared with the decoder.
    pub(crate) fn shared_api(self) -> Option<fc_media::GpuApi> {
        match self {
            HwDeviceKind::D3D11va => Some(fc_media::GpuApi::D3D11),
            HwDeviceKind::VideoToolbox | HwDeviceKind::Vaapi => None,
        }
    }
}

/// Which device a decoder runs on, for remembering what it can't decode: the renderer's
/// device (by its native handle, which stays unique while the device lives), or the default
/// device FFmpeg opens for `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DeviceKey {
    pub kind: HwDeviceKind,
    pub native: usize,
}

impl DeviceKey {
    /// The device a session with `prefs` would decode on with `kind`.
    pub fn for_prefs(kind: HwDeviceKind, prefs: &fc_media::DecodePreferences) -> DeviceKey {
        let native = prefs
            .device
            .as_deref()
            .filter(|d| Some(d.api()) == kind.shared_api())
            .map_or(0, |d| d.native_handle() as usize);
        DeviceKey { kind, native }
    }
}

/// A stream format, as far as hardware decoders care: codec, profile, pixel layout and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FormatKey {
    pub codec: i32,
    pub profile: i32,
    pub format: i32,
    pub width: i32,
    pub height: i32,
}

impl FormatKey {
    pub fn of(par: &ffi::AVCodecParameters) -> FormatKey {
        FormatKey {
            // SAFETY: live parameters.
            codec: unsafe { crate::raw::codec_id(par) },
            profile: par.profile,
            format: par.format,
            width: par.width,
            height: par.height,
        }
    }
}

fn rejected() -> &'static Mutex<HashSet<(DeviceKey, FormatKey)>> {
    static REJECTED: OnceLock<Mutex<HashSet<(DeviceKey, FormatKey)>>> = OnceLock::new();
    REJECTED.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Records that `device` turned down `format` (it decoded in software after all), for the
/// rest of this process.
pub(crate) fn remember_rejected(device: DeviceKey, format: FormatKey) {
    rejected()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert((device, format));
}

/// Whether `device` turned down `format` earlier in this process.
pub(crate) fn was_rejected(device: DeviceKey, format: FormatKey) -> bool {
    rejected()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&(device, format))
}

/// Forgets what FFmpeg's own devices (not a renderer's) turned down, so a test can see a
/// rejection happen again.
#[cfg(test)]
pub(crate) fn forget_own_device_rejections() {
    rejected()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(device, _)| device.native != 0);
}

/// A reference to an FFmpeg hardware device context.
pub(crate) struct HwDevice {
    pub kind: HwDeviceKind,
    pub key: DeviceKey,
    pub buf: *mut ffi::AVBufferRef,
}

// SAFETY: AVBufferRef is reference counted with atomic counts; the device contexts used here
// are thread-safe for decoding (D3D11VA locks around its context calls).
unsafe impl Send for HwDevice {}

impl Drop for HwDevice {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { ffi::av_buffer_unref(&mut self.buf) };
    }
}

impl HwDevice {
    /// Opens FFmpeg's default device of `kind`. A kind that failed to open once in this
    /// process isn't tried again: some fail slowly (VAAPI on Windows spends hundreds of
    /// milliseconds) and noisily, and a missing device doesn't appear mid-session.
    pub fn open(kind: HwDeviceKind) -> Option<HwDevice> {
        static UNAVAILABLE: Mutex<Vec<HwDeviceKind>> = Mutex::new(Vec::new());
        let unavailable = || UNAVAILABLE.lock().unwrap_or_else(|e| e.into_inner());
        if unavailable().contains(&kind) {
            return None;
        }
        let mut buf = ptr::null_mut();
        // SAFETY: out-parameter call; null device string and options pick the default adapter.
        let (r, _logged) = crate::log::capture(|| unsafe {
            ffi::av_hwdevice_ctx_create(
                &mut buf,
                kind.device_type(),
                ptr::null(),
                ptr::null_mut(),
                0,
            )
        });
        if r < 0 || buf.is_null() {
            unavailable().push(kind);
            return None;
        }
        Some(HwDevice {
            kind,
            key: DeviceKey { kind, native: 0 },
            buf,
        })
    }

    /// Decodes on a device the renderer owns, so frames can be sampled without copies. Fails
    /// with the reason for a device decoders can't use: one made without video support, one
    /// FFmpeg can't initialize, or a device API this build can't share yet.
    pub fn shared(device: &dyn fc_media::GpuDevice) -> Result<HwDevice, String> {
        let native = device.native_handle();
        if native.is_null() {
            return Err("the renderer's GPU device has no native handle".into());
        }
        match device.api() {
            // SAFETY: `GpuDevice`'s contract: a non-null handle of a D3D11 device is a live
            // `ID3D11Device` while `device` lives, and `shared` takes its own references.
            #[cfg(windows)]
            fc_media::GpuApi::D3D11 => unsafe { d3d11::shared(native) },
            api => Err(format!("decoders can't share a {api:?} device yet")),
        }
    }
}

/// FFmpeg's D3D11VA device context wrapped around the renderer's `ID3D11Device`.
///
/// FFmpeg's hardware context headers differ per platform, so this is Windows only.
/// Equivalents for VideoToolbox and Vulkan go next to it when those ports start. COM calls go
/// through the vtables directly, so this crate needs no Windows bindings.
#[cfg(windows)]
mod d3d11 {
    use std::os::raw::c_void;
    use std::ptr;

    use ffmpeg_next::ffi;

    use super::{DeviceKey, HwDevice, HwDeviceKind};

    const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
    const D3D11_BIND_DECODER: u32 = 0x200;

    /// `IID_ID3D11Multithread`, 9B7E4E00-342C-4106-A19F-4F2704F689F0.
    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);
    const IID_ID3D11_MULTITHREAD: Guid = Guid(
        0x9B7E_4E00,
        0x342C,
        0x4106,
        [0xA1, 0x9F, 0x4F, 0x27, 0x04, 0xF6, 0x89, 0xF0],
    );

    const D3D11_CREATE_DEVICE_VIDEO_SUPPORT: u32 = 0x800;

    // Vtable slots. IUnknown: QueryInterface 0, AddRef 1, Release 2.
    // ID3D11Device: GetCreationFlags 38, GetImmediateContext 40. ID3D11Multithread: Enter 3,
    // Leave 4, GetMultithreadProtected 6.
    const QUERY_INTERFACE: usize = 0;
    const ADD_REF: usize = 1;
    const RELEASE: usize = 2;
    const GET_CREATION_FLAGS: usize = 38;
    const GET_IMMEDIATE_CONTEXT: usize = 40;
    const ENTER: usize = 3;
    const LEAVE: usize = 4;
    const GET_MULTITHREAD_PROTECTED: usize = 6;

    /// The function in vtable slot `slot` of COM object `obj`.
    ///
    /// SAFETY: `obj` is a live COM object whose vtable has at least `slot + 1` entries.
    unsafe fn method(obj: *mut c_void, slot: usize) -> *const c_void {
        // SAFETY: a COM object starts with a pointer to its vtable of function pointers.
        unsafe { *(*(obj as *const *const *const c_void)).add(slot) }
    }

    unsafe fn add_ref(obj: *mut c_void) {
        // SAFETY: IUnknown::AddRef on a live object.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(method(obj, ADD_REF));
            f(obj);
        }
    }

    unsafe fn release(obj: *mut c_void) {
        // SAFETY: IUnknown::Release of a reference we own.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(method(obj, RELEASE));
            f(obj);
        }
    }

    unsafe extern "C" fn enter(multithread: *mut c_void) {
        // SAFETY: `multithread` is the ID3D11Multithread stored by `shared`, alive until
        // `release_lock` runs when the device context is freed.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) =
                std::mem::transmute(method(multithread, ENTER));
            f(multithread);
        }
    }

    unsafe extern "C" fn leave(multithread: *mut c_void) {
        // SAFETY: as in `enter`.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) =
                std::mem::transmute(method(multithread, LEAVE));
            f(multithread);
        }
    }

    /// `AVHWDeviceContext.free`: drops the lock's reference after FFmpeg released the device.
    unsafe extern "C" fn release_lock(ctx: *mut ffi::AVHWDeviceContext) {
        // SAFETY: called once by FFmpeg while freeing the context; `user_opaque` holds our
        // ID3D11Multithread reference or null.
        unsafe {
            let mt = (*ctx).user_opaque;
            if !mt.is_null() {
                (*ctx).user_opaque = ptr::null_mut();
                release(mt);
            }
        }
    }

    /// The immediate context's `ID3D11Multithread`, when multithread protection is on.
    /// `FRAMECUT_D3D11_PRIVATE_LOCK` set in the environment turns sharing it off (each session
    /// then takes FFmpeg's own mutex), for comparing the two; on the 60 fps cuts bench they
    /// measured the same.
    ///
    /// SAFETY: `context` is a live ID3D11DeviceContext.
    unsafe fn multithread_lock(context: *mut c_void) -> Option<*mut c_void> {
        if std::env::var_os("FRAMECUT_D3D11_PRIVATE_LOCK").is_some() {
            return None;
        }
        // SAFETY: QueryInterface and GetMultithreadProtected on live COM objects.
        unsafe {
            let qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 =
                std::mem::transmute(method(context, QUERY_INTERFACE));
            let mut mt = ptr::null_mut();
            if qi(context, &IID_ID3D11_MULTITHREAD, &mut mt) < 0 || mt.is_null() {
                return None;
            }
            let protected: unsafe extern "system" fn(*mut c_void) -> i32 =
                std::mem::transmute(method(mt, GET_MULTITHREAD_PROTECTED));
            if protected(mt) == 0 {
                // Without protection the renderer doesn't use this lock either; FFmpeg's own
                // lock is no worse.
                release(mt);
                return None;
            }
            Some(mt)
        }
    }

    /// FFmpeg's D3D11VA device context on `native`.
    ///
    /// # Safety
    ///
    /// `native` is a live `ID3D11Device` for the duration of the call.
    pub(super) unsafe fn shared(native: *mut c_void) -> Result<HwDevice, String> {
        // SAFETY: `native` is a live ID3D11Device. FFmpeg releases `device` and
        // `device_context` when the context is freed, so each gets its own reference.
        unsafe {
            // Some drivers hand out the video interfaces of a device made without video
            // support, but decoding on it is unsupported: don't try.
            let creation_flags: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(method(native, GET_CREATION_FLAGS));
            if creation_flags(native) & D3D11_CREATE_DEVICE_VIDEO_SUPPORT == 0 {
                return Err("the renderer's Direct3D 11 device has no video support".into());
            }
            let mut buf = ffi::av_hwdevice_ctx_alloc(HwDeviceKind::D3D11va.device_type());
            if buf.is_null() {
                return Err("out of memory for a D3D11VA device context".into());
            }
            let devctx = (*buf).data as *mut ffi::AVHWDeviceContext;
            let d3d = (*devctx).hwctx as *mut ffi::AVD3D11VADeviceContext;
            add_ref(native);
            (*d3d).device = native as *mut ffi::ID3D11Device;
            let get_context: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) =
                std::mem::transmute(method(native, GET_IMMEDIATE_CONTEXT));
            let mut context = ptr::null_mut();
            get_context(native, &mut context);
            if !context.is_null() {
                (*d3d).device_context = context as *mut ffi::ID3D11DeviceContext;
                // Decoders lock around their context calls. With the renderer's own lock
                // (the context's multithread critical section, which it also holds around
                // its call sequences) every decoder session and the renderer serialize on
                // one recursive lock, instead of each session taking a private mutex.
                if let Some(mt) = multithread_lock(context) {
                    (*d3d).lock = Some(enter);
                    (*d3d).unlock = Some(leave);
                    (*d3d).lock_ctx = mt;
                    (*devctx).user_opaque = mt;
                    (*devctx).free = Some(release_lock);
                }
            }
            // Shader-readable decoder textures: the renderer samples them directly.
            (*d3d).BindFlags = D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;
            let (r, logged) = crate::log::capture(|| ffi::av_hwdevice_ctx_init(buf));
            if r < 0 {
                ffi::av_buffer_unref(&mut buf);
                let why =
                    crate::log::explain(&logged).map_or_else(|| crate::av_err(r), str::to_string);
                return Err(format!(
                    "FFmpeg can't decode on the renderer's Direct3D 11 device ({why})"
                ));
            }
            Ok(HwDevice {
                kind: HwDeviceKind::D3D11va,
                key: DeviceKey {
                    kind: HwDeviceKind::D3D11va,
                    native: native as usize,
                },
                buf,
            })
        }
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
        // SAFETY: non-null config from FFmpeg's static table.
        let cfg = unsafe { &*cfg };
        // SAFETY: a field of it.
        let device = unsafe { crate::raw::read_enum(ptr::addr_of!(cfg.device_type)) };
        if device == kind.device_type() as i32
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

/// `get_format` callback: picks the hardware format in the context's [`PacketTag`], or falls
/// back to the first software format when the decoder doesn't offer it (for example HEVC
/// 4:2:2 on GPUs without that profile).
pub(crate) unsafe extern "C" fn get_format(
    ctx: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    const NONE: i32 = ffi::AVPixelFormat::AV_PIX_FMT_NONE as i32;
    // SAFETY: FFmpeg passes a valid context and a list terminated by AV_PIX_FMT_NONE.
    unsafe {
        let tag = (*ctx).opaque as *const PacketTag;
        let wanted = if tag.is_null() {
            NONE
        } else {
            (*tag).hw_format
        };
        let mut first_sw = ffi::AVPixelFormat::AV_PIX_FMT_NONE;
        let mut p = formats;
        loop {
            let number = crate::raw::read_enum(p);
            if number == NONE {
                return first_sw;
            }
            let format = crate::convert::pix_fmt(number);
            if number == wanted {
                return format;
            }
            let desc = ffi::av_pix_fmt_desc_get(format);
            let is_hw = desc.is_null() || (*desc).flags & ffi::AV_PIX_FMT_FLAG_HWACCEL as u64 != 0;
            if !is_hw && first_sw as i32 == NONE {
                first_sw = format;
            }
            p = p.add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejections_are_per_device_and_format() {
        let gpu = DeviceKey {
            kind: HwDeviceKind::D3D11va,
            native: 0x1000,
        };
        let other_gpu = DeviceKey {
            native: 0x2000,
            ..gpu
        };
        let hevc422 = FormatKey {
            codec: ffi::AVCodecID::AV_CODEC_ID_HEVC as i32,
            profile: 4,
            format: ffi::AVPixelFormat::AV_PIX_FMT_YUV422P10LE as i32,
            width: 3840,
            height: 2160,
        };
        let hevc420 = FormatKey {
            format: ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE as i32,
            profile: 2,
            ..hevc422
        };
        assert!(!was_rejected(gpu, hevc422));
        remember_rejected(gpu, hevc422);
        assert!(was_rejected(gpu, hevc422));
        assert!(!was_rejected(gpu, hevc420));
        assert!(!was_rejected(other_gpu, hevc422));
    }
}
