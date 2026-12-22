//! Decoded video frames.
//!
//! A frame holds a shared reference to its pixels, either CPU planes or a GPU surface. The
//! provider keeps ownership of the underlying buffer until the last reference is dropped, so
//! frames cross threads and stages without copies.

use std::any::Any;
use std::fmt::Debug;
use std::sync::Arc;

use fc_core::Time;

use crate::source::{ColorTags, PixelLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Which GPU API a surface belongs to. Consumers check this before downcasting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuApi {
    D3D11,
    D3D12,
    Vulkan,
    Metal,
}

/// CPU-visible planes, borrowed from a provider-owned buffer.
pub trait CpuPlanes: Send + Sync + Debug {
    fn plane_count(&self) -> usize;
    /// Bytes of plane `index`, `stride(index) * rows` long, or empty when there is no such
    /// plane or it can't be read top-down (a negative line size). Consumers check the length
    /// before reading rows.
    fn plane(&self, index: usize) -> &[u8];
    /// Bytes from one row of plane `index` to the next (0 when [`CpuPlanes::plane`] is empty).
    fn stride(&self, index: usize) -> usize;
}

/// A decoded picture that lives on the GPU. The platform adapter that imports it reads
/// [`GpuSurface::native`] after checking [`GpuSurface::api`], or downcasts through
/// [`GpuSurface::as_any`].
///
/// # Safety
///
/// Adapters dereference the handle [`GpuSurface::native`] returns, so an implementation must
/// return either a null handle (nothing to import) or a live object of the type
/// [`NativeTexture`] names for [`GpuSurface::api`], with `slice` one of its array slices, and
/// keep it alive and unchanged for as long as the surface lives. Adapters still check what
/// they can (device, format, size) before use.
pub unsafe trait GpuSurface: Send + Sync + Debug {
    fn api(&self) -> GpuApi;
    fn as_any(&self) -> &dyn Any;
    /// The native texture holding the picture, valid while this surface lives. See the
    /// trait's safety contract.
    fn native(&self) -> NativeTexture;
}

/// A native GPU picture. Meaning per [`GpuApi`]:
/// D3D11: `ID3D11Texture2D*` and its array slice. Metal: a `CVPixelBufferRef` (slice 0).
/// Vulkan: a `VkImage` handle and its array layer. A null handle means the surface can't be
/// imported this way (an adapter may still downcast it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NativeTexture {
    pub handle: *mut std::ffi::c_void,
    pub slice: u32,
}

// SAFETY: a plain handle value; using it is the importer's responsibility.
unsafe impl Send for NativeTexture {}
unsafe impl Sync for NativeTexture {}

/// A GPU device owned by the renderer, handed to decoders so their frames land on the same
/// device and can be sampled without copies.
///
/// # Safety
///
/// Providers call into the handle [`GpuDevice::native_handle`] returns (a D3D11 decoder reads
/// the device's creation flags and immediate context and takes references to them), so an
/// implementation must return either a null handle (decoders then don't share the device) or
/// a live device of the type named there for [`GpuDevice::api`], the same one on every call,
/// kept alive for as long as this object lives.
pub unsafe trait GpuDevice: Send + Sync + Debug {
    fn api(&self) -> GpuApi;
    /// The native device: `ID3D11Device*`, `id<MTLDevice>`, `VkDevice` and so on. The
    /// renderer keeps it alive for as long as this object lives; decoders take their own
    /// reference if they need one. See the trait's safety contract.
    fn native_handle(&self) -> *mut std::ffi::c_void;
    /// Why the device stopped working, once it has. Cheap: ask whenever something that used it
    /// failed.
    ///
    /// A lost device never works again, and neither do the frames and decoders made on it.
    /// Whoever shares it recovers like this:
    ///
    /// 1. drop every frame, decoder and other resource of this device;
    /// 2. ask the renderer's sink for its device again: it replaces a lost one, or still
    ///    answers with this one while no replacement can be made (a driver being installed);
    /// 3. open decoders on the replacement and decode the current picture again.
    ///
    /// The default is for devices that can't tell.
    fn lost(&self) -> Option<DeviceLoss> {
        None
    }
}

/// Why a [`GpuDevice`] stopped working.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceLoss {
    pub kind: DeviceLossKind,
    /// The graphics API's own code for the reason, for logs.
    pub code: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceLossKind {
    /// The graphics adapter is gone or its driver was updated, restarted or disabled.
    Removed,
    /// The GPU stopped answering while it ran this device's work, and the system reset it.
    Hung,
    /// The system reset the GPU for another reason, often another program's work.
    Reset,
    /// The driver failed.
    Driver,
    Other,
}

impl std::fmt::Display for DeviceLoss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.kind {
            DeviceLossKind::Removed => "the graphics adapter was removed or its driver changed",
            DeviceLossKind::Hung => "the graphics card stopped responding and was reset",
            DeviceLossKind::Reset => "the graphics card was reset",
            DeviceLossKind::Driver => "the graphics driver failed",
            DeviceLossKind::Other => "the graphics device stopped working",
        };
        write!(f, "{what} ({:#010x})", self.code)
    }
}

impl std::error::Error for DeviceLoss {}

#[derive(Debug, Clone)]
pub enum FrameData {
    Cpu(Arc<dyn CpuPlanes>),
    Gpu(Arc<dyn GpuSurface>),
}

#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Stream index inside the source file.
    pub stream: u32,
    /// Presentation time from the container, including any stream start offset.
    pub pts: Time,
    pub duration: Option<Time>,
    /// Coded size of the picture buffer.
    pub width: u32,
    pub height: u32,
    /// Region that holds the picture, before rotation.
    pub visible: Rect,
    pub layout: PixelLayout,
    /// Color tags of this frame, which may differ from the stream's.
    pub color: ColorTags,
    pub data: FrameData,
}

impl VideoFrame {
    /// End of this frame's display interval, if its duration is known.
    pub fn end(&self) -> Option<Time> {
        self.pts.checked_add(self.duration?).ok()
    }

    pub fn is_gpu(&self) -> bool {
        matches!(self.data, FrameData::Gpu(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Device;

    // SAFETY: a null handle: nothing to share.
    unsafe impl GpuDevice for Device {
        fn api(&self) -> GpuApi {
            GpuApi::Vulkan
        }
        fn native_handle(&self) -> *mut std::ffi::c_void {
            std::ptr::null_mut()
        }
    }

    #[test]
    fn a_device_that_cannot_tell_is_not_lost() {
        assert_eq!(Device.lost(), None);
    }

    #[test]
    fn a_loss_reads_as_a_sentence_with_its_code() {
        let loss = DeviceLoss {
            kind: DeviceLossKind::Hung,
            code: 0x887A_0006_u32 as i32,
        };
        assert_eq!(
            loss.to_string(),
            "the graphics card stopped responding and was reset (0x887a0006)"
        );
    }
}
