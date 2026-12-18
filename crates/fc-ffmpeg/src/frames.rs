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

impl FfmpegCpuFrame {
    /// Where plane `index` starts and its length, `stride * rows`, when all of it lies inside
    /// one of the frame's buffers. `None` for planes that don't exist, bottom-up planes
    /// (negative line sizes) and extents that overflow or leave their buffer.
    fn extent(&self, index: usize) -> Option<(*const u8, usize)> {
        let f = self.frame.get();
        if index >= self.planes {
            return None;
        }
        let data = *f.data.get(index)?;
        if data.is_null() {
            return None;
        }
        let stride = usize::try_from(f.linesize[index]).ok()?;
        let len = stride.checked_mul(self.rows[index])?;
        let start = data as usize;
        let end = start.checked_add(len)?;
        let inside = buffers(f).any(|(buffer, size)| {
            let b = buffer as usize;
            start >= b && b.checked_add(size).is_some_and(|b_end| end <= b_end)
        });
        inside.then_some((data as *const u8, len))
    }
}

/// The data ranges of a frame's buffers.
fn buffers(f: &ffi::AVFrame) -> impl Iterator<Item = (*const u8, usize)> + '_ {
    let extended: &[*mut ffi::AVBufferRef] = match usize::try_from(f.nb_extended_buf) {
        Ok(n) if n > 0 && !f.extended_buf.is_null() => {
            // SAFETY: FFmpeg keeps `nb_extended_buf` buffer references there.
            unsafe { std::slice::from_raw_parts(f.extended_buf, n) }
        }
        _ => &[],
    };
    f.buf
        .iter()
        .chain(extended)
        .filter(|b| !b.is_null())
        // SAFETY: non-null buffer references of a live frame.
        .map(|&b| unsafe { ((*b).data as *const u8, (*b).size) })
}

impl CpuPlanes for FfmpegCpuFrame {
    fn plane_count(&self) -> usize {
        self.planes
    }

    fn plane(&self, index: usize) -> &[u8] {
        match self.extent(index) {
            // SAFETY: the extent lies inside one of the frame's buffers, which live as long
            // as the frame and aren't written once it is decoded.
            Some((data, len)) => unsafe { std::slice::from_raw_parts(data, len) },
            None => &[],
        }
    }

    fn stride(&self, index: usize) -> usize {
        if self.extent(index).is_none() {
            return 0;
        }
        self.frame
            .get()
            .linesize
            .get(index)
            .and_then(|&l| usize::try_from(l).ok())
            .unwrap_or(0)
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

    /// The native handles FFmpeg stores for the frame:
    /// D3D11VA: `ID3D11Texture2D*` (`data[0]`) and the array slice index (`data[1]`).
    /// VideoToolbox: `CVPixelBufferRef` (`data[3]`) and 0.
    /// VAAPI: `VASurfaceID` (`data[3]`, as a pointer-sized integer) and 0.
    pub fn native_handles(&self) -> (*mut std::ffi::c_void, usize) {
        let f = self.frame.get();
        match self.kind {
            HwDeviceKind::D3D11va => (f.data[0] as *mut std::ffi::c_void, f.data[1] as usize),
            HwDeviceKind::VideoToolbox | HwDeviceKind::Vaapi => {
                (f.data[3] as *mut std::ffi::c_void, 0)
            }
        }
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

// SAFETY: `native` is the frame's own texture (D3D11: an `ID3D11Texture2D` and one of its
// array slices; VideoToolbox: a `CVPixelBufferRef`), kept alive by the frame's buffer
// reference and not written while the frame is shared. VAAPI surfaces are no `VkImage`, so
// they report a null handle.
unsafe impl GpuSurface for FfmpegHwFrame {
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
        let (handle, slice) = match self.kind {
            HwDeviceKind::D3D11va | HwDeviceKind::VideoToolbox => self.native_handles(),
            HwDeviceKind::Vaapi => (std::ptr::null_mut(), 0),
        };
        fc_media::NativeTexture {
            handle,
            // FFmpeg's slice indices are small; an impossible one stays impossible.
            slice: u32::try_from(slice).unwrap_or(u32::MAX),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 64x48 YUV 4:2:0 frame with buffers from FFmpeg.
    fn yuv420() -> OwnedFrame {
        let f = OwnedFrame::alloc();
        // SAFETY: a fresh frame described, then given buffers.
        unsafe {
            (*f.0).format = ffi::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
            (*f.0).width = 64;
            (*f.0).height = 48;
            assert!(ffi::av_frame_get_buffer(f.0, 0) >= 0);
        }
        f
    }

    #[test]
    fn planes_span_their_rows_inside_the_frames_buffers() {
        let f = FfmpegCpuFrame::new(yuv420());
        assert_eq!(f.plane_count(), 3);
        for (i, rows) in [(0, 48), (1, 24), (2, 24)] {
            assert!(f.stride(i) >= if i == 0 { 64 } else { 32 });
            assert_eq!(f.plane(i).len(), f.stride(i) * rows, "plane {i}");
        }
        assert!(f.plane(3).is_empty());
        assert_eq!(f.stride(3), 0);
    }

    #[test]
    fn bottom_up_and_oversized_planes_are_empty() {
        let raw = yuv420();
        // SAFETY: pointer and line size changes inside our own frame; its buffers are freed
        // through `buf`, not `data`.
        unsafe {
            // A bottom-up luma plane: data at the last row, a negative line size.
            let ls = (*raw.0).linesize[0];
            (*raw.0).data[0] = (*raw.0).data[0].add(ls as usize * 47);
            (*raw.0).linesize[0] = -ls;
            // A chroma plane whose rows would run past its buffer.
            (*raw.0).linesize[1] = i32::MAX;
        }
        let f = FfmpegCpuFrame::new(raw);
        assert!(f.plane(0).is_empty());
        assert_eq!(f.stride(0), 0);
        assert!(f.plane(1).is_empty());
        assert_eq!(f.stride(1), 0);
        assert_eq!(
            f.plane(2).len(),
            f.stride(2) * 24,
            "untouched planes stay readable"
        );
    }
}
