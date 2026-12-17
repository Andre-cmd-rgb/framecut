//! Owned FFmpeg frames exposed through `fc-media`'s frame traits.

use std::any::Any;
use std::fmt;

use fc_media::{CpuPlanes, GpuApi, GpuSurface};
use ffmpeg_next::ffi;

use crate::hw::HwDeviceKind;

/// One owned `AVFrame` reference.
pub(crate) struct OwnedFrame(pub *mut ffi::AVFrame);

// SAFETY: an AVFrame reference is immutable once decoded; its buffers are reference counted
// with atomic counts, so sharing and dropping across threads is fine.
unsafe impl Send for OwnedFrame {}
unsafe impl Sync for OwnedFrame {}

impl OwnedFrame {
    pub fn alloc() -> OwnedFrame {
        // SAFETY: plain allocation.
        let frame = unsafe { ffi::av_frame_alloc() };
        // Every use dereferences the frame, so a failed allocation must stop here.
        assert!(!frame.is_null(), "out of memory allocating a frame");
        OwnedFrame(frame)
    }

    pub fn get(&self) -> &ffi::AVFrame {
        // SAFETY: allocated in `alloc` and alive until drop.
        unsafe { &*self.0 }
    }
}

impl Drop for OwnedFrame {
    fn drop(&mut self) {
        // SAFETY: we own this frame.
        unsafe { ffi::av_frame_free(&mut self.0) };
    }
}

/// CPU planes of a software-decoded frame. No copy: the planes borrow FFmpeg's buffers.
pub struct FfmpegCpuFrame {
    frame: OwnedFrame,
    rows: [usize; 4],
    planes: usize,
}

impl FfmpegCpuFrame {
    pub(crate) fn new(frame: OwnedFrame) -> FfmpegCpuFrame {
        let f = frame.get();
        // SAFETY: descriptor lookup accepts any format and returns null for unknown ones.
        let desc = unsafe { ffi::av_pix_fmt_desc_get(crate::convert::pix_fmt(f.format)) };
        let (planes, chroma_h) = if desc.is_null() {
            (1, 0)
        } else {
            // SAFETY: valid descriptor.
            let d = unsafe { &*desc };
            let planes = d.comp[..(d.nb_components as usize).min(4)]
                .iter()
                .map(|c| c.plane as usize + 1)
                .max()
                .unwrap_or(1);
            (planes, d.log2_chroma_h)
        };
        let h = f.height.max(0) as usize;
        let ch = (h + (1 << chroma_h) - 1) >> chroma_h;
        let mut rows = [0; 4];
        for (i, r) in rows.iter_mut().enumerate().take(planes) {
            *r = if i == 0 || i == 3 { h } else { ch };
        }
        FfmpegCpuFrame {
            frame,
            rows,
            planes,
        }
    }
}

impl fmt::Debug for FfmpegCpuFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fr = self.frame.get();
        write!(
            f,
            "FfmpegCpuFrame({}x{}, {} planes)",
            fr.width, fr.height, self.planes
        )
    }
}

impl CpuPlanes for FfmpegCpuFrame {
    fn plane_count(&self) -> usize {
        self.planes
    }

    fn plane(&self, index: usize) -> &[u8] {
        let f = self.frame.get();
        if index >= self.planes || f.data[index].is_null() {
            return &[];
        }
        let stride = f.linesize[index].max(0) as usize;
        // SAFETY: FFmpeg allocates at least `linesize * rows` bytes per plane.
        unsafe { std::slice::from_raw_parts(f.data[index], stride * self.rows[index]) }
    }

    fn stride(&self, index: usize) -> usize {
        self.frame
            .get()
            .linesize
            .get(index)
            .copied()
            .unwrap_or(0)
            .max(0) as usize
    }
}

/// A hardware-decoded frame still on the GPU. Platform adapters downcast to this type and
/// read the native handles.
pub struct FfmpegHwFrame {
    frame: OwnedFrame,
    kind: HwDeviceKind,
}

impl FfmpegHwFrame {
    pub(crate) fn new(frame: OwnedFrame, kind: HwDeviceKind) -> FfmpegHwFrame {
        FfmpegHwFrame { frame, kind }
    }

    pub fn device_kind(&self) -> HwDeviceKind {
        self.kind
    }

    /// The native handles FFmpeg stores in `data[0]` and `data[1]`:
    /// D3D11VA: `ID3D11Texture2D*` and the array slice index.
    /// VideoToolbox: `CVPixelBufferRef` and unused.
    /// VAAPI: `VASurfaceID` (as a pointer-sized integer) and unused.
    pub fn native_handles(&self) -> (*mut std::ffi::c_void, usize) {
        let f = self.frame.get();
        (f.data[0] as *mut std::ffi::c_void, f.data[1] as usize)
    }

    /// The `AVBufferRef` of the frame pool (`hw_frames_ctx`), for adapters that need the
    /// device or the texture description.
    pub fn hw_frames_ctx(&self) -> *mut std::ffi::c_void {
        self.frame.get().hw_frames_ctx as *mut std::ffi::c_void
    }
}

impl fmt::Debug for FfmpegHwFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (handle, index) = self.native_handles();
        write!(
            f,
            "FfmpegHwFrame({}, {handle:p}[{index}])",
            self.kind.name()
        )
    }
}

impl GpuSurface for FfmpegHwFrame {
    fn api(&self) -> GpuApi {
        match self.kind {
            HwDeviceKind::D3D11va => GpuApi::D3D11,
            HwDeviceKind::VideoToolbox => GpuApi::Metal,
            HwDeviceKind::Vaapi => GpuApi::Vulkan,
        }
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn native(&self) -> fc_media::NativeTexture {
        let (handle, slice) = self.native_handles();
        fc_media::NativeTexture {
            handle,
            slice: slice as u32,
        }
    }
}
