//! Rendered titles kept between frames, so a static title rasterizes once per output size.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::raster::{PixelFormat, TitleImage, render};
use crate::spec::TitleSpec;

/// A memory-bounded cache of rendered titles, shared between threads.
///
/// Entries are keyed by how a title looks ([`TitleSpec::appearance_key`]) and the output
/// size and format, so fades and moving the clip never re-rasterize. When the cache grows
/// past its budget, the least recently used images are dropped; the image just rendered is
/// always kept.
#[derive(Debug)]
pub struct TitleCache {
    budget: usize,
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<Key, Entry>,
    bytes: usize,
    clock: u64,
    renders: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    appearance: String,
    width: u32,
    height: u32,
    format: PixelFormat,
}

#[derive(Debug)]
struct Entry {
    image: Arc<TitleImage>,
    last_used: u64,
}

impl Default for TitleCache {
    fn default() -> Self {
        TitleCache::new(TitleCache::DEFAULT_BUDGET)
    }
}

impl TitleCache {
    /// 64 MiB: dozens of 4K lower thirds, since only the pixels a title touches are stored.
    pub const DEFAULT_BUDGET: usize = 64 << 20;

    pub fn new(budget_bytes: usize) -> TitleCache {
        TitleCache {
            budget: budget_bytes,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The rendered title, from the cache or rasterized now.
    ///
    /// Rasterization runs outside the lock, so other threads can use the cache meanwhile.
    /// If two threads ask for the same new title at once, both rasterize and the first
    /// result is kept.
    ///
    /// Looking up serializes the title to build its key (a few microseconds), so a
    /// compositor should hold on to the returned image while a clip's title and output size
    /// stay the same, and call this again only when one of them changes.
    pub fn get(
        &self,
        spec: &TitleSpec,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Arc<TitleImage> {
        let key = Key {
            appearance: spec.appearance_key(),
            width,
            height,
            format,
        };
        {
            let mut inner = self.lock();
            inner.clock += 1;
            let now = inner.clock;
            if let Some(entry) = inner.entries.get_mut(&key) {
                entry.last_used = now;
                return entry.image.clone();
            }
        }
        let image = Arc::new(render(spec, width, height, format));
        let mut inner = self.lock();
        inner.renders += 1;
        inner.clock += 1;
        let now = inner.clock;
        if let Some(entry) = inner.entries.get_mut(&key) {
            entry.last_used = now;
            return entry.image.clone();
        }
        inner.bytes += image.byte_len();
        inner.entries.insert(
            key,
            Entry {
                image: image.clone(),
                last_used: now,
            },
        );
        while inner.bytes > self.budget && inner.entries.len() > 1 {
            let oldest = inner
                .entries
                .iter()
                .filter(|(_, e)| e.last_used != now)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest else { break };
            if let Some(entry) = inner.entries.remove(&oldest) {
                inner.bytes -= entry.image.byte_len();
            }
        }
        image
    }

    /// Number of cached images.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Bytes of pixel data held.
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// How many times a title was rasterized since the cache was created.
    pub fn renders(&self) -> u64 {
        self.lock().renders
    }

    /// Drops every cached image (for example when the project closes).
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.bytes = 0;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::Template;
    use fc_core::Time;

    #[test]
    fn static_titles_render_once_per_size() {
        let cache = TitleCache::default();
        let mut spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide"]);
        let a = cache.get(&spec, 1920, 1080, PixelFormat::Rgba8);
        let b = cache.get(&spec, 1920, 1080, PixelFormat::Rgba8);
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(cache.renders(), 1);

        // Fades don't change the image.
        spec.fade_in = Time::from_secs_int(2);
        let c = cache.get(&spec, 1920, 1080, PixelFormat::Rgba8);
        assert!(Arc::ptr_eq(&a, &c));
        assert_eq!(cache.renders(), 1);

        // Another size or format does.
        cache.get(&spec, 3840, 2160, PixelFormat::Rgba8);
        cache.get(&spec, 1920, 1080, PixelFormat::Rgba16);
        assert_eq!(cache.renders(), 3);
        assert_eq!(cache.len(), 3);

        spec.lines[1].text = "Fisherman".into();
        cache.get(&spec, 1920, 1080, PixelFormat::Rgba8);
        assert_eq!(cache.renders(), 4);
        assert!(cache.bytes() > 0);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn the_budget_evicts_least_recently_used() {
        let titles: Vec<TitleSpec> = ["One", "Two", "Three"]
            .into_iter()
            .map(|t| TitleSpec::new(Template::CenteredTitle, [t]))
            .collect();
        let probe = TitleCache::default();
        let size = probe
            .get(&titles[0], 1280, 720, PixelFormat::Rgba8)
            .byte_len();
        let cache = TitleCache::new(size * 2 + size / 2);
        cache.get(&titles[0], 1280, 720, PixelFormat::Rgba8);
        cache.get(&titles[1], 1280, 720, PixelFormat::Rgba8);
        cache.get(&titles[0], 1280, 720, PixelFormat::Rgba8); // touch "One"
        cache.get(&titles[2], 1280, 720, PixelFormat::Rgba8); // evicts "Two"
        assert!(cache.bytes() <= size * 2 + size / 2);
        let renders = cache.renders();
        cache.get(&titles[0], 1280, 720, PixelFormat::Rgba8);
        assert_eq!(cache.renders(), renders, "\"One\" stayed");
        cache.get(&titles[1], 1280, 720, PixelFormat::Rgba8);
        assert_eq!(cache.renders(), renders + 1, "\"Two\" was evicted");

        // An image larger than the whole budget is still kept until the next one.
        let tiny = TitleCache::new(1);
        tiny.get(&titles[0], 1280, 720, PixelFormat::Rgba8);
        assert_eq!(tiny.len(), 1);
        tiny.get(&titles[1], 1280, 720, PixelFormat::Rgba8);
        assert_eq!(tiny.len(), 1);
    }
}
