//! Thumbnails: one decoded frame, averaged down on the CPU, converted to a Rec.709 display
//! signal through `fc_color`'s reference pipeline and the clip's input profile, rotated for
//! display and cached on disk.
//!
//! Decoding uses software with one thread: for a single small picture that is the cheapest
//! path, needs no GPU device and keeps the GPU free for playback. The picture is averaged in
//! code-value space before the color conversion, so only the output pixels go through the
//! (exact, `f64`) reference math.
//!
//! [`Thumbnailer`] runs requests on a small pool with two priorities. Visible requests (on
//! screen, or asked for explicitly) always run. Background requests (clips not on screen)
//! run only when the power profile allows offscreen thumbnails, with at most
//! `background_threads` workers; on battery they wait, holding no thread, until the profile
//! changes or they are cancelled.

use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use fc_color::pipeline::{Grade, OutputTransform, ReferencePipeline};
use fc_color::yuv::yuv_codes_to_rgb;
use fc_color::{BitDepth, InputProfile, Range, YuvFormat, YuvMatrix};
use fc_core::{MediaId, Time};
use fc_media::{
    ChromaSubsampling, ColorTags, CpuPlanes, DecodePreferences, FrameData, HardwarePreference,
    MediaError, ProviderRegistry, VideoFrame,
};
use fc_power::PowerProfile;
use serde::Serialize;

use crate::cache::{key_bytes, providers_key, write_atomic};
use crate::catalog::SourceRole;
use crate::error::CatalogError;
use crate::file::FileStamp;
use crate::hash::hex_digest;
use crate::pool::{WorkPool, panic_message};
use crate::qoi;
use crate::suggest::{yuv_matrix, yuv_range};

/// Version of the thumbnail cache. Bump when rendering changes.
pub const THUMBNAIL_FORMAT: u32 = 1;
/// Subfolder of the cache directory for thumbnails.
pub const THUMBNAIL_DIR: &str = "thumb-v1";

/// The box a thumbnail must fit in. Pictures keep their display aspect ratio and are never
/// enlarged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ThumbnailSize {
    pub max_width: u32,
    pub max_height: u32,
}

impl ThumbnailSize {
    /// A 16:9 cell, sharp at 1.5–2× display scaling in a compact media browser.
    pub const DEFAULT: ThumbnailSize = ThumbnailSize {
        max_width: 320,
        max_height: 180,
    };
}

impl Default for ThumbnailSize {
    fn default() -> Self {
        ThumbnailSize::DEFAULT
    }
}

/// Everything needed to render (or find in the cache) one thumbnail. Built by
/// [`crate::Catalog::thumbnail_spec`]; independent of the catalog afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbnailSpec {
    pub media: MediaId,
    pub role: SourceRole,
    pub path: PathBuf,
    pub stamp: FileStamp,
    pub stream: u32,
    /// Clockwise display rotation of the decoded picture.
    pub rotation: u16,
    pub sample_aspect_ratio: Option<(u32, u32)>,
    /// The stream's color tags; the decoded frame's own tags take precedence.
    pub tagged: ColorTags,
    /// The input profile to convert through. `None` shows the signal as decoded
    /// (unmanaged), as for sources with no matching profile.
    pub profile: Option<InputProfile>,
    /// The frame displayed at this time; `None` is the first frame.
    pub at: Option<Time>,
    pub size: ThumbnailSize,
}

impl ThumbnailSpec {
    /// The cache key: file identity, providers, frame, size, rotation and the full profile,
    /// so editing a profile or overriding it renders a new thumbnail.
    pub fn cache_key(&self, providers: &str) -> String {
        #[derive(Debug, Serialize)]
        struct Key<'a> {
            format: u32,
            providers: &'a str,
            path: &'a PathBuf,
            stamp: &'a FileStamp,
            stream: u32,
            rotation: u16,
            sar: Option<(u32, u32)>,
            tagged: &'a ColorTags,
            profile: Option<&'a InputProfile>,
            at: Option<Time>,
            size: ThumbnailSize,
        }
        let key = Key {
            format: THUMBNAIL_FORMAT,
            providers,
            path: &self.path,
            stamp: &self.stamp,
            stream: self.stream,
            rotation: self.rotation,
            sar: self.sample_aspect_ratio,
            tagged: &self.tagged,
            profile: self.profile.as_ref(),
            at: self.at,
            size: self.size,
        };
        hex_digest(&key_bytes(&key))
    }
}

/// How a thumbnail's colors were produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbnailColor {
    /// Converted through this input profile to Rec.709.
    Profile(String),
    /// No profile: the decoded signal shown as is.
    Unmanaged,
}

/// A small display-ready picture: RGBA8, rows top to bottom, already rotated. Values are a
/// Rec.709 display signal, shown on an sRGB display as is, like the viewer does.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub color: ThumbnailColor,
}

impl fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thumbnail")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("color", &self.color)
            .finish_non_exhaustive()
    }
}

fn color_of(spec: &ThumbnailSpec) -> ThumbnailColor {
    spec.profile
        .as_ref()
        .map_or(ThumbnailColor::Unmanaged, |p| {
            ThumbnailColor::Profile(p.id.clone())
        })
}

/// Display size fitted into `size`, and the same size before rotation (what is rendered
/// before the final turn).
fn fitted_size(
    width: u32,
    height: u32,
    sar: Option<(u32, u32)>,
    rotation: u16,
    size: ThumbnailSize,
) -> ((u32, u32), (u32, u32)) {
    let (n, d) = sar.unwrap_or((1, 1));
    let w = f64::from(width) * f64::from(n.max(1)) / f64::from(d.max(1));
    let h = f64::from(height);
    let turned = rotation % 180 == 90;
    let (dw, dh) = if turned { (h, w) } else { (w, h) };
    let scale = (f64::from(size.max_width) / dw)
        .min(f64::from(size.max_height) / dh)
        .min(1.0);
    let out = (
        (dw * scale).round().max(1.0) as u32,
        (dh * scale).round().max(1.0) as u32,
    );
    let stored = if turned { (out.1, out.0) } else { out };
    (out, stored)
}

/// Reads Y′CbCr samples from CPU planes: planar (three planes) or semi-planar (luma plus
/// interleaved chroma), 8-bit or 16-bit little-endian containers.
struct Planes<'a> {
    y: (&'a [u8], usize),
    u: (&'a [u8], usize),
    v: (&'a [u8], usize),
    semi: bool,
    wide: bool,
    /// Right shift for samples stored in the high bits (semi-planar 10/12-bit).
    shift: u32,
    sx: u32,
    sy: u32,
}

impl<'a> Planes<'a> {
    fn new(frame: &VideoFrame, cpu: &'a dyn CpuPlanes) -> Result<Planes<'a>, CatalogError> {
        let layout = &frame.layout;
        let unsupported = || CatalogError::PixelLayout(layout.format.clone());
        let (sx, sy) = match layout.chroma {
            ChromaSubsampling::Cs420 => (1, 1),
            ChromaSubsampling::Cs422 => (1, 0),
            ChromaSubsampling::Cs444 => (0, 0),
            ChromaSubsampling::None => return Err(unsupported()),
        };
        let wide = match layout.bit_depth {
            8 => false,
            9..=16 => true,
            _ => return Err(unsupported()),
        };
        let plane = |i: usize| (cpu.plane(i), cpu.stride(i));
        let planes = match cpu.plane_count() {
            2 => Planes {
                y: plane(0),
                u: plane(1),
                v: plane(1),
                semi: true,
                wide,
                shift: if wide {
                    16 - u32::from(layout.bit_depth)
                } else {
                    0
                },
                sx,
                sy,
            },
            3 | 4 if layout.planar => Planes {
                y: plane(0),
                u: plane(1),
                v: plane(2),
                semi: false,
                wide,
                shift: 0,
                sx,
                sy,
            },
            _ => return Err(unsupported()),
        };
        // Every sample the averaging reads must be inside its plane, so a decoder handing
        // over a short buffer gives an error instead of a panic.
        let vis = frame.visible;
        let (right, bottom) = (
            u64::from(vis.x) + u64::from(vis.width),
            u64::from(vis.y) + u64::from(vis.height),
        );
        let bytes = if wide { 2 } else { 1 };
        let (cright, cbottom) = (right.div_ceil(1 << sx), bottom.div_ceil(1 << sy));
        let chroma_samples = if planes.semi { 2 } else { 1 };
        let fits = vis.width > 0
            && vis.height > 0
            && covers(planes.y, bottom, right * bytes)
            && covers(planes.u, cbottom, cright * chroma_samples * bytes)
            && covers(planes.v, cbottom, cright * chroma_samples * bytes);
        if !fits {
            return Err(CatalogError::PixelLayout(format!(
                "{} planes smaller than the visible picture",
                layout.format
            )));
        }
        Ok(planes)
    }

    /// Sum of samples `index` (in sample units, with `step` between consecutive ones) over
    /// columns `x0..x1` and rows `y0..y1` of a plane.
    fn sum(
        &self,
        plane: (&[u8], usize),
        xs: (usize, usize),
        ys: (usize, usize),
        step: usize,
        offset: usize,
    ) -> u64 {
        let (data, stride) = plane;
        let mut total = 0u64;
        for y in ys.0..ys.1 {
            let row = &data[y * stride..];
            if self.wide {
                for x in xs.0..xs.1 {
                    let i = (x * step + offset) * 2;
                    total += u64::from(u16::from_le_bytes([row[i], row[i + 1]]));
                }
            } else {
                for x in xs.0..xs.1 {
                    total += u64::from(row[x * step + offset]);
                }
            }
        }
        total
    }
}

/// Whether `rows` rows of `row_bytes` bytes each fit in a plane with the given stride.
fn covers((data, stride): (&[u8], usize), rows: u64, row_bytes: u64) -> bool {
    let stride = stride as u64;
    rows == 0
        || (row_bytes <= stride
            && (rows - 1)
                .checked_mul(stride)
                .and_then(|n| n.checked_add(row_bytes))
                .is_some_and(|n| n <= data.len() as u64))
}

enum ColorPath {
    Managed(Box<ReferencePipeline>),
    Unmanaged(YuvFormat),
}

impl ColorPath {
    fn rgb(&self, codes: [f64; 3]) -> [f64; 3] {
        match self {
            // Thumbnails are shown on an sRGB monitor, like the viewer: re-encode the Rec.709
            // signal for it, or the picture looks milky (see `rec709_to_srgb_display`).
            ColorPath::Managed(p) => fc_color::pipeline::rec709_to_srgb_display(p.process(codes)),
            ColorPath::Unmanaged(f) => fc_color::pipeline::rec709_to_srgb_display(yuv_codes_to_rgb(codes, f)),
        }
    }
}

/// Renders a thumbnail, without the cache. `cancelled` is checked after decoding.
pub fn render_thumbnail(
    spec: &ThumbnailSpec,
    registry: &ProviderRegistry,
    cancelled: &AtomicBool,
) -> Result<Thumbnail, CatalogError> {
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Avoid,
        max_threads: 1,
        ..Default::default()
    };
    let frame = {
        let mut session = registry.open_video(&spec.path, spec.stream, &prefs)?;
        if let Some(at) = spec.at {
            session.seek(at)?;
        }
        session.next_frame()?.ok_or_else(|| {
            MediaError::Unsupported(format!("{} has no video frames", spec.path.display()))
        })?
    };
    if cancelled.load(Ordering::Acquire) {
        return Err(CatalogError::Cancelled);
    }
    let FrameData::Cpu(cpu) = &frame.data else {
        return Err(CatalogError::PixelLayout("GPU surface".into()));
    };
    let planes = Planes::new(&frame, cpu.as_ref())?;
    let depth = BitDepth::new(frame.layout.bit_depth)
        .ok_or_else(|| CatalogError::PixelLayout(frame.layout.format.clone()))?;

    let matrix = yuv_matrix(&frame.color.matrix).or_else(|| yuv_matrix(&spec.tagged.matrix));
    let range = yuv_range(frame.color.range).or_else(|| yuv_range(spec.tagged.range));
    let color = match &spec.profile {
        Some(profile) => ColorPath::Managed(Box::new(ReferencePipeline::new(
            profile,
            profile.yuv_format(matrix, range, depth),
            Grade::NEUTRAL,
            // The same neutral view as the viewer, highlight roll-off included.
            OutputTransform::rec709_view(&profile.transfer),
        )?)),
        None => ColorPath::Unmanaged(YuvFormat {
            matrix: matrix.unwrap_or(YuvMatrix::Bt709),
            range: range.unwrap_or(Range::Limited),
            depth,
        }),
    };

    let vis = frame.visible;
    let (display, (ow, oh)) = fitted_size(
        vis.width,
        vis.height,
        spec.sample_aspect_ratio,
        spec.rotation,
        spec.size,
    );
    // Source columns and rows averaged into each output pixel.
    let spans = |n: u32, start: u32, len: u32| -> Vec<(usize, usize)> {
        (0..n)
            .map(|i| {
                let a = u64::from(start) + u64::from(i) * u64::from(len) / u64::from(n);
                let b = u64::from(start) + u64::from(i + 1) * u64::from(len) / u64::from(n);
                (a as usize, b.max(a + 1) as usize)
            })
            .collect()
    };
    let cols = spans(ow, vis.x, vis.width);
    let rows = spans(oh, vis.y, vis.height);
    let chroma = |(a, b): (usize, usize), s: u32| {
        let a2 = a >> s;
        let b2 = ((b + (1 << s) - 1) >> s).max(a2 + 1);
        (a2, b2)
    };
    let (cstep, uoff, voff) = if planes.semi { (2, 0, 1) } else { (1, 0, 0) };
    let scale = f64::from(1u32 << planes.shift);

    let mut rgba = Vec::with_capacity(ow as usize * oh as usize * 4);
    for &ys in &rows {
        let cys = chroma(ys, planes.sy);
        for &xs in &cols {
            let cxs = chroma(xs, planes.sx);
            let n_luma = ((xs.1 - xs.0) * (ys.1 - ys.0)) as f64;
            let n_chroma = ((cxs.1 - cxs.0) * (cys.1 - cys.0)) as f64;
            let y = planes.sum(planes.y, xs, ys, 1, 0) as f64 / n_luma / scale;
            let u = planes.sum(planes.u, cxs, cys, cstep, uoff) as f64 / n_chroma / scale;
            let v = planes.sum(planes.v, cxs, cys, cstep, voff) as f64 / n_chroma / scale;
            let rgb = color.rgb([y, u, v]);
            rgba.extend(rgb.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8));
            rgba.push(255);
        }
    }
    drop(frame);
    let rgba = rotate_cw(&rgba, ow, oh, spec.rotation);
    Ok(Thumbnail {
        width: display.0,
        height: display.1,
        rgba,
        color: color_of(spec),
    })
}

/// Rotates an RGBA8 image clockwise by 0, 90, 180 or 270 degrees.
fn rotate_cw(rgba: &[u8], w: u32, h: u32, degrees: u16) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let px = |x: usize, y: usize| &rgba[(y * w + x) * 4..(y * w + x) * 4 + 4];
    let mut out = Vec::with_capacity(rgba.len());
    match degrees % 360 {
        90 => {
            // Output is h wide and w tall; output (x', y') comes from (y', h - 1 - x').
            for y2 in 0..w {
                for x2 in 0..h {
                    out.extend_from_slice(px(y2, h - 1 - x2));
                }
            }
        }
        180 => {
            for y2 in 0..h {
                for x2 in 0..w {
                    out.extend_from_slice(px(w - 1 - x2, h - 1 - y2));
                }
            }
        }
        270 => {
            for y2 in 0..w {
                for x2 in 0..h {
                    out.extend_from_slice(px(w - 1 - y2, x2));
                }
            }
        }
        _ => out.extend_from_slice(rgba),
    }
    out
}

/// Thumbnails on disk as QOI images, named by [`ThumbnailSpec::cache_key`].
#[derive(Debug, Clone)]
pub struct ThumbnailCache {
    dir: Option<PathBuf>,
}

impl ThumbnailCache {
    pub fn new(cache_dir: &std::path::Path) -> ThumbnailCache {
        ThumbnailCache {
            dir: Some(cache_dir.join(THUMBNAIL_DIR)),
        }
    }

    pub fn disabled() -> ThumbnailCache {
        ThumbnailCache { dir: None }
    }

    pub fn load(&self, key: &str, color: ThumbnailColor) -> Option<Thumbnail> {
        let bytes = std::fs::read(self.dir.as_ref()?.join(format!("{key}.qoi"))).ok()?;
        let (width, height, rgba) = qoi::decode_rgba(&bytes)?;
        Some(Thumbnail {
            width,
            height,
            rgba,
            color,
        })
    }

    pub fn store(&self, key: &str, thumb: &Thumbnail) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let bytes = qoi::encode_rgba(thumb.width, thumb.height, &thumb.rgba);
        write_atomic(dir, &format!("{key}.qoi"), &bytes)
    }
}

/// How urgent a thumbnail request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailPriority {
    /// On screen, or requested by the user: runs in every power profile.
    Visible,
    /// Not on screen: runs only when the power profile allows offscreen thumbnails.
    Background,
}

impl ThumbnailPriority {
    fn lane(self) -> usize {
        match self {
            ThumbnailPriority::Visible => 0,
            ThumbnailPriority::Background => 1,
        }
    }
}

/// Results from a [`Thumbnailer`]. Cancelled requests produce no event.
#[derive(Debug, Clone)]
pub enum ThumbnailEvent {
    Ready {
        ticket: u64,
        media: MediaId,
        thumbnail: Arc<Thumbnail>,
        /// Read from the disk cache rather than decoded.
        cached: bool,
    },
    Failed {
        ticket: u64,
        media: MediaId,
        error: String,
    },
}

struct ThumbJob {
    ticket: u64,
    spec: ThumbnailSpec,
    cancelled: Arc<AtomicBool>,
}

struct ThumbShared {
    registry: ProviderRegistry,
    cache: ThumbnailCache,
    providers: String,
    events: Mutex<Sender<ThumbnailEvent>>,
}

impl ThumbShared {
    fn run(&self, job: ThumbJob) {
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        let key = job.spec.cache_key(&self.providers);
        let result = match self.cache.load(&key, color_of(&job.spec)) {
            Some(t) => Ok((t, true)),
            // A decoder that panics on a damaged file still answers the request.
            None => catch_unwind(AssertUnwindSafe(|| {
                render_thumbnail(&job.spec, &self.registry, &job.cancelled)
            }))
            .unwrap_or_else(|panic| Err(CatalogError::Internal(panic_message(panic.as_ref()))))
            .map(|t| {
                let _ = self.cache.store(&key, &t);
                (t, false)
            }),
        };
        if job.cancelled.load(Ordering::Acquire) {
            return;
        }
        let event = match result {
            Ok((thumbnail, cached)) => ThumbnailEvent::Ready {
                ticket: job.ticket,
                media: job.spec.media,
                thumbnail: Arc::new(thumbnail),
                cached,
            },
            Err(CatalogError::Cancelled) => return,
            Err(e) => ThumbnailEvent::Failed {
                ticket: job.ticket,
                media: job.spec.media,
                error: e.to_string(),
            },
        };
        let _ = self
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(event);
    }
}

/// A pending thumbnail request.
pub struct ThumbnailTicket {
    id: u64,
    cancelled: Arc<AtomicBool>,
    pool: WorkPool<ThumbJob>,
}

impl fmt::Debug for ThumbnailTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThumbnailTicket")
            .field("id", &self.id)
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ThumbnailTicket {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Withdraws the request. A render already running finishes but reports nothing.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let id = self.id;
        self.pool.take_where(|j| j.ticket == id);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Moves a queued request to the front of another priority, for example when its clip
    /// scrolls into view.
    pub fn set_priority(&self, priority: ThumbnailPriority) {
        let id = self.id;
        self.pool.move_to_front(priority.lane(), |j| j.ticket == id);
    }
}

/// Renders thumbnails on a small pool, visible requests first, within the power profile.
pub struct Thumbnailer {
    pool: WorkPool<ThumbJob>,
    next_ticket: AtomicU64,
}

impl fmt::Debug for Thumbnailer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Thumbnailer")
            .field("pool", &self.pool)
            .finish()
    }
}

fn thumbnail_limits(power: &PowerProfile) -> (usize, [usize; 2]) {
    let visible = if power.background.thumbnails_on_screen {
        usize::from(power.decoder_threads).clamp(1, 4)
    } else {
        0
    };
    let background = if power.background.thumbnails_offscreen {
        usize::from(power.background_threads).clamp(1, 4)
    } else {
        0
    };
    (visible.max(background), [visible, background])
}

impl Thumbnailer {
    /// A thumbnailer and the channel its results arrive on. `cache_dir` holds the thumbnail
    /// cache (see [`THUMBNAIL_DIR`]); `None` disables it.
    pub fn new(
        registry: ProviderRegistry,
        cache_dir: Option<&std::path::Path>,
        power: &PowerProfile,
    ) -> (Thumbnailer, Receiver<ThumbnailEvent>) {
        let (tx, rx) = channel();
        let shared = Arc::new(ThumbShared {
            providers: providers_key(&registry),
            registry,
            cache: cache_dir.map_or_else(ThumbnailCache::disabled, ThumbnailCache::new),
            events: Mutex::new(tx),
        });
        let pool = WorkPool::new("thumbnails", 2, move |job: ThumbJob, _| shared.run(job));
        let (threads, lanes) = thumbnail_limits(power);
        pool.set_limits(threads, &lanes);
        (
            Thumbnailer {
                pool,
                next_ticket: AtomicU64::new(1),
            },
            rx,
        )
    }

    /// Queues a request. Its result arrives as a [`ThumbnailEvent`] with the ticket's id.
    pub fn request(&self, spec: ThumbnailSpec, priority: ThumbnailPriority) -> ThumbnailTicket {
        let id = self.next_ticket.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pool.push(
            priority.lane(),
            ThumbJob {
                ticket: id,
                spec,
                cancelled: Arc::clone(&cancelled),
            },
            false,
        );
        ThumbnailTicket {
            id,
            cancelled,
            pool: self.pool.clone(),
        }
    }

    /// Applies a new power profile at the next job boundary.
    pub fn set_power_profile(&self, power: &PowerProfile) {
        let (threads, lanes) = thumbnail_limits(power);
        self.pool.set_limits(threads, &lanes);
    }

    /// Withdraws every queued background request, for example after a big scroll.
    pub fn cancel_background(&self) {
        for job in self.pool.take_lane(ThumbnailPriority::Background.lane()) {
            job.cancelled.store(true, Ordering::Release);
        }
    }

    /// Requests waiting, including background ones paused by the power profile.
    pub fn queued(&self) -> usize {
        self.pool.queued()
    }

    /// Blocks until nothing runnable is left (paused background requests stay queued).
    pub fn wait_idle(&self) {
        self.pool.wait_idle();
    }
}

impl Drop for Thumbnailer {
    fn drop(&mut self) {
        for job in self.pool.take_where(|_| true) {
            job.cancelled.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_keeping_aspect_and_rotation() {
        let size = ThumbnailSize::DEFAULT;
        assert_eq!(
            fitted_size(3840, 2160, None, 0, size),
            ((320, 180), (320, 180))
        );
        assert_eq!(
            fitted_size(1920, 1440, None, 0, size),
            ((240, 180), (240, 180))
        );
        // Portrait: displayed 2160x3840, rendered stored-side-up then turned.
        assert_eq!(
            fitted_size(3840, 2160, None, 90, size),
            ((101, 180), (180, 101))
        );
        // Anamorphic 2x squeeze displays twice as wide.
        assert_eq!(
            fitted_size(1440, 1080, Some((2, 1)), 0, size),
            ((320, 120), (320, 120))
        );
        // Never enlarged.
        assert_eq!(fitted_size(64, 36, None, 0, size), ((64, 36), (64, 36)));
    }

    #[test]
    fn rotation_moves_corners_clockwise() {
        // 2x1 image: red, green.
        let img = [255, 0, 0, 255, 0, 255, 0, 255];
        let r90 = rotate_cw(&img, 2, 1, 90);
        // Now 1 wide, 2 tall: red on top, green below.
        assert_eq!(r90, [255, 0, 0, 255, 0, 255, 0, 255]);
        let r180 = rotate_cw(&img, 2, 1, 180);
        assert_eq!(r180, [0, 255, 0, 255, 255, 0, 0, 255]);
        let r270 = rotate_cw(&img, 2, 1, 270);
        assert_eq!(r270, [0, 255, 0, 255, 255, 0, 0, 255]);
        // 2x2: top-left goes to top-right under 90°.
        let sq = [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4];
        let r = rotate_cw(&sq, 2, 2, 90);
        let firsts: Vec<u8> = r.chunks(4).map(|p| p[0]).collect();
        assert_eq!(firsts, [3, 1, 4, 2]);
        let r = rotate_cw(&sq, 2, 2, 270);
        let firsts: Vec<u8> = r.chunks(4).map(|p| p[0]).collect();
        assert_eq!(firsts, [2, 4, 1, 3]);
    }
}
