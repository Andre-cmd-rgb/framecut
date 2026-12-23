//! Owned FFmpeg frames exposed through `fc-media`'s frame traits.

use std::any::Any;
use std::fmt;

use fc_media::{CpuPlanes, GpuApi, GpuSurface, MediaError};
use ffmpeg_next::ffi;

use crate::hw::HwDeviceKind;
use crate::{av_err, ff_err};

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

/// CPU planes of a software-decoded frame. No copy, as long as the planes can be read from
/// top to bottom: they borrow FFmpeg's buffers.
pub struct FfmpegCpuFrame {
    frame: OwnedFrame,
    rows: [usize; 4],
    planes: usize,
}

impl FfmpegCpuFrame {
    /// Every plane of the result can be read. Fails for a frame whose rows aren't inside its
    /// buffers.
    pub(crate) fn new(frame: OwnedFrame) -> Result<FfmpegCpuFrame, MediaError> {
        let cpu = FfmpegCpuFrame::borrow(frame);
        let mut planes = 0..cpu.planes;
        if planes.all(|i| cpu.extent(i).is_some()) {
            return Ok(cpu);
        }
        // Some decoders store the last row first (raw video from Windows), and a cropped
        // plane's last row can end with its buffer.
        let damaged = || ff_err("decoded frame", format!("{cpu:?} is not in its buffers"));
        if !(0..cpu.planes).all(|i| cpu.rows_are_inside(i)) {
            return Err(damaged());
        }
        let from = cpu.frame.get();
        let copy = OwnedFrame::alloc();
        // SAFETY: a fresh frame described like `from`, given buffers and filled from rows
        // that were checked.
        let r = unsafe {
            let to = &mut *copy.0;
            (to.format, to.width, to.height) = (from.format, from.width, from.height);
            let r = ffi::av_frame_get_buffer(copy.0, 0);
            if r < 0 {
                r
            } else {
                ffi::av_frame_copy(copy.0, cpu.frame.0)
            }
        };
        if r < 0 {
            return Err(ff_err("copy frame", av_err(r)));
        }
        let copied = FfmpegCpuFrame::borrow(copy);
        let mut planes = 0..copied.planes;
        if planes.all(|i| copied.extent(i).is_some()) {
            Ok(copied)
        } else {
            Err(damaged())
        }
    }

    fn borrow(frame: OwnedFrame) -> FfmpegCpuFrame {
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
    /// Bytes of picture in a row of plane `index`. `None` for planes that don't exist and
    /// pictures without any.
    fn row_bytes(&self, index: usize) -> Option<usize> {
        let f = self.frame.get();
        if index >= self.planes || self.rows[index] == 0 {
            return None;
        }
        // SAFETY: arithmetic on a described format; unknown ones give an error.
        let bytes = unsafe {
            ffi::av_image_get_linesize(crate::convert::pix_fmt(f.format), f.width, index as i32)
        };
        usize::try_from(bytes).ok().filter(|&b| b > 0)
    }

    /// Whether every row of plane `index`, stored in either direction, lies inside one of the
    /// frame's buffers.
    fn rows_are_inside(&self, index: usize) -> bool {
        let f = self.frame.get();
        let Some(bytes) = self.row_bytes(index) else {
            return false;
        };
        let (Some(&data), Some(&stride)) = (f.data.get(index), f.linesize.get(index)) else {
            return false;
        };
        if data.is_null() {
            return false;
        }
        let first = data as i128;
        let last = first + (self.rows[index] as i128 - 1) * i128::from(stride);
        let end = first.max(last) + bytes as i128;
        buffers(f).any(|(buffer, size)| {
            let b = buffer as i128;
            first.min(last) >= b && end <= b + size as i128
        })
    }

    /// Where plane `index` starts and its length, `stride * rows`, when all of it lies inside
    /// one of the frame's buffers. `None` for planes that don't exist, bottom-up planes
    /// (negative line sizes), rows longer than their line size, and extents that overflow or
    /// leave their buffer.
    fn extent(&self, index: usize) -> Option<(*const u8, usize)> {
        let f = self.frame.get();
        let bytes = self.row_bytes(index)?;
        let data = *f.data.get(index)?;
        if data.is_null() {
            return None;
        }
        let stride = usize::try_from(f.linesize[index]).ok()?;
        if stride < bytes {
            return None;
        }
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
        let f = FfmpegCpuFrame::new(yuv420()).unwrap();
        assert_eq!(f.plane_count(), 3);
        for (i, rows) in [(0, 48), (1, 24), (2, 24)] {
            assert!(f.stride(i) >= if i == 0 { 64 } else { 32 });
            assert_eq!(f.plane(i).len(), f.stride(i) * rows, "plane {i}");
        }
        assert!(f.plane(3).is_empty());
        assert_eq!(f.stride(3), 0);
    }

    /// A frame whose rows hold their numbers, with luma stored from the last row to the
    /// first, as raw video from Windows is.
    fn bottom_up() -> OwnedFrame {
        let raw = yuv420();
        // SAFETY: writes inside our own frame's planes, then pointer and line size changes;
        // its buffers are freed through `buf`, not `data`.
        unsafe {
            let f = &mut *raw.0;
            for (plane, rows) in [(0, 48), (1, 24), (2, 24)] {
                let width = if plane == 0 { 64 } else { 32 };
                for y in 0..rows {
                    let row = f.data[plane].add(y * f.linesize[plane] as usize);
                    let number = if plane == 0 { 47 - y } else { y };
                    row.write_bytes(number as u8, width);
                }
            }
            f.data[0] = f.data[0].add(f.linesize[0] as usize * 47);
            f.linesize[0] = -f.linesize[0];
        }
        raw
    }

    #[test]
    fn bottom_up_planes_are_turned_around() {
        let f = FfmpegCpuFrame::new(bottom_up()).unwrap();
        for (i, rows, width) in [(0, 48, 64), (1, 24, 32), (2, 24, 32)] {
            assert_eq!(f.plane(i).len(), f.stride(i) * rows);
            for y in 0..rows {
                let row = &f.plane(i)[y * f.stride(i)..][..width];
                assert!(row.iter().all(|&v| v == y as u8), "plane {i}, row {y}");
            }
        }
    }

    #[test]
    fn a_plane_whose_last_row_ends_with_its_buffer_is_copied() {
        let raw = yuv420();
        // SAFETY: a pointer change inside our own frame, whose rows are padded.
        unsafe {
            let f = &mut *raw.0;
            f.width = 32;
            let end = (*f.buf[0]).data.add((*f.buf[0]).size);
            f.data[0] = end.sub(f.linesize[0] as usize * 47 + 32);
        }
        let f = FfmpegCpuFrame::new(raw).unwrap();
        assert_eq!(f.plane(0).len(), f.stride(0) * 48);
    }

    #[test]
    fn planes_outside_their_buffers_are_refused() {
        type Damage = fn(&mut ffi::AVFrame);
        let damages: [(&str, Damage); 8] = [
            ("a huge stride", |f| f.linesize[1] = i32::MAX),
            ("a huge negative stride", |f| f.linesize[1] = i32::MIN),
            ("bottom-up from the first row", |f| {
                f.linesize[0] = -f.linesize[0]
            }),
            ("no plane", |f| f.data[2] = std::ptr::null_mut()),
            ("too many rows", |f| f.height = 1 << 20),
            ("no rows", |f| f.height = 0),
            ("rows of nothing", |f| f.width = -1),
            ("rows longer than the buffer", |f| f.width = 1 << 20),
        ];
        for (what, damage) in damages {
            let raw = yuv420();
            // SAFETY: field changes in our own frame; its buffers are freed through `buf`.
            damage(unsafe { &mut *raw.0 });
            assert!(FfmpegCpuFrame::new(raw).is_err(), "{what}");
        }
    }
}
