//! Immutable GPU assets: 3D LUTs and title crops, uploaded once per device and content and
//! kept within byte budgets.
//!
//! Entries are keyed by the identity of the shared value they were made from (an
//! `Arc<Lut3d>`, an `Arc<TitleImage>`), held weakly: the allocation can't be reused for other
//! contents while the entry exists, and the pixels themselves are freed as soon as nobody
//! else holds them (an entry whose value is gone can never be hit again and is dropped).
//! Entries used by the last two submissions are pinned, so the two LUTs of a dissolve between
//! two grades stay resident together; the rest are evicted least recently used once a budget
//! is exceeded.
//!
//! The cache has its own lock, separate from the sink that owns the renderer, so a decode
//! thread can upload a plan's assets ahead of time ([`Assets::prepare_plan`]) without waiting
//! for a present. Textures are made outside that lock (they are device calls, which need
//! neither it nor the context lock).

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use fc_color::Lut3d;
use fc_playback::plan::{FramePlan, Input};
use fc_titles::TitleImage;
use windows::Win32::Graphics::Direct3D::{
    D3D11_SRV_DIMENSION_TEXTURE2D, D3D11_SRV_DIMENSION_TEXTURE3D,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::D3d11Device;
use crate::composite::Pipeline;
use crate::renderer::RenderError;

/// LUTs resident at most, beyond the pinned ones: a 65³ LUT takes 4.4 MB, a 33³ one 0.6 MB.
const LUT_BUDGET: usize = 32 << 20;
/// Title crops resident at most, beyond the pinned ones: a 4K lower third takes about 18 MB.
const TITLE_BUDGET: usize = 96 << 20;
/// Entries used this recently (in clock ticks, one per submission) are never evicted.
const PINNED_TICKS: u64 = 2;

struct Entry<T> {
    held: Weak<T>,
    view: ID3D11ShaderResourceView,
    bytes: usize,
    last_use: u64,
}

struct ByteCache<T> {
    entries: Vec<Entry<T>>,
    bytes: usize,
    budget: usize,
    /// Textures made since the renderer was made.
    uploads: u64,
}

impl<T> ByteCache<T> {
    fn new(budget: usize) -> ByteCache<T> {
        ByteCache {
            entries: Vec::new(),
            bytes: 0,
            budget,
            uploads: 0,
        }
    }

    /// Drops entries whose value nobody holds anymore: they can't be hit again.
    fn purge(&mut self) {
        let mut freed = 0;
        self.entries.retain(|e| {
            let alive = e.held.strong_count() > 0;
            if !alive {
                freed += e.bytes;
            }
            alive
        });
        self.bytes -= freed;
    }

    fn find(&mut self, value: &Arc<T>, now: u64) -> Option<ID3D11ShaderResourceView> {
        let e = self
            .entries
            .iter_mut()
            .find(|e| std::ptr::eq(e.held.as_ptr(), Arc::as_ptr(value)))?;
        e.last_use = now;
        Some(e.view.clone())
    }

    /// Adds `view` for `value` unless another thread did meanwhile (then its view is kept),
    /// then evicts unpinned entries beyond the budget.
    fn insert(
        &mut self,
        value: &Arc<T>,
        view: ID3D11ShaderResourceView,
        bytes: usize,
        now: u64,
    ) -> ID3D11ShaderResourceView {
        if let Some(existing) = self.find(value, now) {
            return existing;
        }
        self.purge();
        self.entries.push(Entry {
            held: Arc::downgrade(value),
            view: view.clone(),
            bytes,
            last_use: now,
        });
        self.bytes += bytes;
        self.uploads += 1;
        while self.bytes > self.budget {
            let oldest = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.last_use + PINNED_TICKS <= now)
                .min_by_key(|(_, e)| e.last_use)
                .map(|(i, _)| i);
            let Some(i) = oldest else { break };
            let e = self.entries.swap_remove(i);
            self.bytes -= e.bytes;
        }
        view
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

struct State {
    luts: ByteCache<Lut3d>,
    titles: ByteCache<TitleImage>,
    clock: u64,
    /// The compositing shaders and states, once something composites.
    pipeline: Option<Arc<Pipeline>>,
}

/// A renderer's LUT and title textures and its compositing pipeline. Shared (`Arc`) with the sink that owns the renderer.
pub(crate) struct Assets {
    device: Arc<D3d11Device>,
    state: Mutex<State>,
}

impl std::fmt::Debug for Assets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.lock();
        f.debug_struct("Assets")
            .field("luts", &s.luts.entries.len())
            .field("titles", &s.titles.entries.len())
            .finish()
    }
}

/// What the cache holds, for [`crate::Resources`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AssetCounts {
    pub luts: usize,
    pub lut_bytes: usize,
    pub lut_uploads: u64,
    pub titles: usize,
    pub title_bytes: usize,
    pub title_uploads: u64,
}

impl Assets {
    pub(crate) fn new(device: Arc<D3d11Device>) -> Assets {
        Assets {
            device,
            state: Mutex::new(State {
                luts: ByteCache::new(LUT_BUDGET),
                titles: ByteCache::new(TITLE_BUDGET),
                clock: 0,
                pipeline: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a submission: entries used from now on are pinned for it and the next one.
    pub(crate) fn tick(&self) {
        let mut s = self.lock();
        s.clock += 1;
        s.luts.purge();
        s.titles.purge();
    }

    /// The compositing pipeline, made on first use (kept from then on: it is small).
    pub(crate) fn pipeline(&self) -> Result<Arc<Pipeline>, RenderError> {
        if let Some(p) = &self.lock().pipeline {
            return Ok(Arc::clone(p));
        }
        let made = Arc::new(Pipeline::new(&self.device.device)?);
        // Two threads may make it at once; the first one's is kept.
        Ok(Arc::clone(self.lock().pipeline.get_or_insert(made)))
    }

    pub(crate) fn has_pipeline(&self) -> bool {
        self.lock().pipeline.is_some()
    }

    /// The texture of `lut` (RGBA32F, n³), uploaded on first use.
    pub(crate) fn lut(&self, lut: &Arc<Lut3d>) -> Result<ID3D11ShaderResourceView, RenderError> {
        {
            let mut s = self.lock();
            let now = s.clock;
            if let Some(view) = s.luts.find(lut, now) {
                return Ok(view);
            }
        }
        let n = lut.size();
        let mut data = Vec::with_capacity(n * n * n);
        for b in 0..n {
            for g in 0..n {
                for r in 0..n {
                    let v = lut.at(r, g, b);
                    data.push([v[0] as f32, v[1] as f32, v[2] as f32, 1.0]);
                }
            }
        }
        let view = create_lut_texture(&self.device.device, n as u32, &data)?;
        let mut s = self.lock();
        let now = s.clock;
        Ok(s.luts.insert(lut, view, data.len() * 16, now))
    }

    /// The texture of a title crop (RGBA16 UNORM at the crop's size, read 1:1), uploaded on
    /// first use. `pixels` are the image's, row by row over the crop.
    pub(crate) fn title(
        &self,
        image: &Arc<TitleImage>,
        pixels: &[u16],
    ) -> Result<ID3D11ShaderResourceView, RenderError> {
        {
            let mut s = self.lock();
            let now = s.clock;
            if let Some(view) = s.titles.find(image, now) {
                return Ok(view);
            }
        }
        let (w, h) = (image.width, image.height);
        let texels = u64::from(w) * u64::from(h);
        if w == 0 || h == 0 || pixels.len() as u64 != texels * 4 {
            return Err(RenderError::Unsupported(format!(
                "a {w}x{h} title crop with {} values instead of {}",
                pixels.len(),
                texels * 4
            )));
        }
        let view = create_title_texture(&self.device.device, (w, h), pixels)?;
        let mut s = self.lock();
        let now = s.clock;
        Ok(s.titles.insert(image, view, pixels.len() * 2, now))
    }

    /// Uploads the LUTs and titles `plan` draws that aren't resident yet. For a decode or
    /// render thread ahead of submission; the present then only looks them up.
    pub(crate) fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        for side in plan.slot.layers.iter().flat_map(|l| l.sides()) {
            match side.input {
                Input::File { look, .. } => {
                    let lut = plan
                        .appearance(look)
                        .and_then(|a| a.grade.lut.as_ref())
                        .filter(|l| l.strength > 0.0);
                    if let Some(l) = lut {
                        self.lut(&l.lut)?;
                    }
                }
                Input::Title(id) => {
                    if let Some(view) = crate::composite::plan_title(plan, id) {
                        self.title(view.image, view.pixels)?;
                    }
                }
                Input::Solid(_) | Input::Inactive => {}
            }
        }
        Ok(())
    }

    pub(crate) fn clear(&self) {
        let mut s = self.lock();
        s.luts.clear();
        s.titles.clear();
    }

    pub(crate) fn counts(&self) -> AssetCounts {
        let mut s = self.lock();
        s.luts.purge();
        s.titles.purge();
        AssetCounts {
            luts: s.luts.entries.len(),
            lut_bytes: s.luts.bytes,
            lut_uploads: s.luts.uploads,
            titles: s.titles.entries.len(),
            title_bytes: s.titles.bytes,
            title_uploads: s.titles.uploads,
        }
    }
}

pub(crate) fn create_lut_texture(
    d: &ID3D11Device,
    n: u32,
    data: &[[f32; 4]],
) -> Result<ID3D11ShaderResourceView, RenderError> {
    let desc = D3D11_TEXTURE3D_DESC {
        Width: n,
        Height: n,
        Depth: n,
        MipLevels: 1,
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr() as *const c_void,
        SysMemPitch: n * 16,
        SysMemSlicePitch: n * n * 16,
    };
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE3D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture3D: D3D11_TEX3D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    assert!(
        data.len() as u64 >= u64::from(n).pow(3),
        "LUT data smaller than n³"
    );
    // SAFETY: `data` holds n³ RGBA f32 texels.
    unsafe {
        let mut tex = None;
        d.CreateTexture3D(&desc, Some(&init), Some(&mut tex))?;
        let mut srv = None;
        d.CreateShaderResourceView(tex.as_ref().unwrap(), Some(&srv_desc), Some(&mut srv))?;
        Ok(srv.unwrap())
    }
}

/// An immutable RGBA16 UNORM texture of `size` holding `pixels` (RGBA rows), and its view.
pub(crate) fn create_title_texture(
    d: &ID3D11Device,
    size: (u32, u32),
    pixels: &[u16],
) -> Result<ID3D11ShaderResourceView, RenderError> {
    // SAFETY: any u16 is two initialized bytes; Direct3D reads them little-endian, the byte
    // order of every machine it runs on.
    let bytes =
        unsafe { std::slice::from_raw_parts(pixels.as_ptr() as *const u8, pixels.len() * 2) };
    create_texture_2d(d, size, DXGI_FORMAT_R16G16B16A16_UNORM, bytes, size.0 * 8)
}

/// An immutable 2D texture of `size` and `format` from `data` (`pitch` bytes per row), and a
/// view of it.
pub(crate) fn create_texture_2d(
    d: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    data: &[u8],
    pitch: u32,
) -> Result<ID3D11ShaderResourceView, RenderError> {
    assert!(
        data.len() as u64 >= u64::from(pitch) * u64::from(size.1),
        "texture data smaller than its rows"
    );
    let data = data.as_ptr() as *const c_void;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data,
        SysMemPitch: pitch,
        SysMemSlicePitch: 0,
    };
    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    // SAFETY: `data` holds `size.1` rows of `pitch` bytes (checked above).
    unsafe {
        let mut tex = None;
        d.CreateTexture2D(&desc, Some(&init), Some(&mut tex))?;
        let mut srv = None;
        d.CreateShaderResourceView(tex.as_ref().unwrap(), Some(&srv_desc), Some(&mut srv))?;
        Ok(srv.unwrap())
    }
}
