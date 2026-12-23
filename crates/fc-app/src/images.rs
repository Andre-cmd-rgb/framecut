//! The pictures the panels show (posters, frames at clips' in points), kept in memory up to a
//! limit and let go in the renderer too.
//!
//! GPUI uploads each image to a texture atlas and keeps it there until it is told to drop it, so
//! an image that is replaced or no longer needed goes through [`ImageCache::take_released`] and
//! `App::drop_image` before the next frame. Pictures on screen are never let go: each panel
//! says which it draws ([`ImageCache::begin`], [`ImageCache::get`]). Past the limit the least
//! recently drawn ones go; the thumbnailer has them on disk, so scrolling back brings them back
//! without decoding.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::Arc;

use gpui::RenderImage;

use crate::ui::panel::PanelKind;

/// Memory for posters: about 280 at their full size.
pub const POSTER_BYTES: usize = 64 << 20;
/// Memory for frames at clips' in points: about 220.
pub const HEAD_FRAME_BYTES: usize = 32 << 20;

/// What the cache knows about a picture.
#[derive(Debug, Clone)]
pub enum Picture {
    Ready(Arc<RenderImage>),
    /// It could not be made; asking again would fail again.
    Failed,
    /// Not in memory: ask the thumbnailer.
    Absent,
}

#[derive(Debug)]
struct Slot {
    /// `None`: it could not be made.
    image: Option<Arc<RenderImage>>,
    bytes: usize,
    /// When it was last drawn, in [`ImageCache::clock`] ticks.
    used: u64,
}

/// Pictures by `K`, up to a number of bytes.
#[derive(Debug)]
pub struct ImageCache<K> {
    slots: HashMap<K, Slot>,
    bytes: usize,
    limit: usize,
    clock: u64,
    /// The panel being drawn, and what each panel drew last time.
    panel: Option<PanelKind>,
    shown: HashMap<PanelKind, HashSet<K>>,
    /// How many pictures a panel was waiting for have arrived, by panel.
    arrivals: HashMap<PanelKind, u64>,
    released: Vec<Arc<RenderImage>>,
}

impl<K: Copy + Eq + Hash> ImageCache<K> {
    pub fn new(limit: usize) -> ImageCache<K> {
        ImageCache {
            slots: HashMap::new(),
            bytes: 0,
            limit,
            clock: 0,
            panel: None,
            shown: HashMap::new(),
            arrivals: HashMap::new(),
            released: Vec::new(),
        }
    }

    /// `panel` is drawn anew: what it showed before no longer counts as on screen.
    pub fn begin(&mut self, panel: PanelKind) {
        self.panel = Some(panel);
        if let Some(shown) = self.shown.get_mut(&panel) {
            shown.clear();
        }
    }

    /// The picture for `key`, which the panel being drawn shows.
    pub fn get(&mut self, key: K) -> Picture {
        if let Some(panel) = self.panel {
            self.shown.entry(panel).or_default().insert(key);
        }
        self.clock += 1;
        match self.slots.get_mut(&key) {
            Some(slot) => {
                slot.used = self.clock;
                slot.image.clone().map_or(Picture::Failed, Picture::Ready)
            }
            None => Picture::Absent,
        }
    }

    /// Takes the picture made for `key` (`None`: it could not be made), in place of the one
    /// before, and lets go of others if there are too many.
    pub fn insert(&mut self, key: K, image: Option<Arc<RenderImage>>) {
        self.remove(key);
        let bytes = image.as_ref().map_or(0, |i| bytes_of(i));
        self.bytes += bytes;
        // Not drawn yet: a picture made ahead of time goes before one that was looked at.
        let used = 0;
        self.slots.insert(key, Slot { image, bytes, used });
        self.trim();
    }

    /// Whether it is in memory, or known not to be possible.
    pub fn contains(&self, key: K) -> bool {
        self.slots.contains_key(&key)
    }

    /// Forgets the picture for `key`: it shows something else now.
    pub fn remove(&mut self, key: K) {
        if let Some(slot) = self.slots.remove(&key) {
            self.bytes -= slot.bytes;
            self.released.extend(slot.image);
        }
    }

    /// Keeps only the pictures `keep` says yes to.
    pub fn retain(&mut self, keep: impl Fn(&K) -> bool) {
        let gone: Vec<K> = self.slots.keys().filter(|k| !keep(k)).copied().collect();
        for key in gone {
            self.remove(key);
        }
    }

    pub fn clear(&mut self) {
        self.retain(|_| false);
        self.shown.clear();
    }

    /// Pictures no panel may draw any more, for `App::drop_image`. Call it before the panels
    /// are drawn.
    pub fn take_released(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.released)
    }

    /// Takes a picture that was asked for ([`ImageCache::insert`]). Returns whether a panel
    /// shows it: one made ahead of time redraws nothing.
    pub fn arrive(&mut self, key: K, image: Option<Arc<RenderImage>>) -> bool {
        self.insert(key, image);
        let mut waited = false;
        for (panel, shown) in &self.shown {
            if shown.contains(&key) {
                *self.arrivals.entry(*panel).or_default() += 1;
                waited = true;
            }
        }
        waited
    }

    /// Part of the key of `panel`: changes when a picture it shows has arrived.
    pub fn arrivals(&self, panel: PanelKind) -> u64 {
        self.arrivals.get(&panel).copied().unwrap_or(0)
    }

    /// Whether a panel showed it (or its place) when it was last drawn.
    fn on_screen(&self, key: &K) -> bool {
        self.shown.values().any(|s| s.contains(key))
    }

    /// Lets go of the least recently drawn pictures until the rest fits, never of one on
    /// screen: the panels would ask for it again at once.
    fn trim(&mut self) {
        if self.bytes <= self.limit {
            return;
        }
        let mut old: Vec<(u64, K)> = self
            .slots
            .iter()
            .filter(|(k, s)| s.image.is_some() && !self.on_screen(k))
            .map(|(k, s)| (s.used, *k))
            .collect();
        old.sort_by_key(|(used, _)| *used);
        // A little below the limit, so a long scroll doesn't sort for every picture.
        let goal = self.limit - self.limit / 8;
        for (_, key) in old {
            if self.bytes <= goal {
                break;
            }
            self.remove(key);
        }
    }
}

fn bytes_of(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|i| image.as_bytes(i))
        .map(<[u8]>::len)
        .sum()
}

/// A thumbnail as GPUI draws it (BGRA). `None` when its size doesn't match its pixels.
pub fn render_image(t: &fc_catalog::Thumbnail) -> Option<Arc<RenderImage>> {
    let mut bgra = t.rgba.clone();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(t.width, t.height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_catalog::{Thumbnail, ThumbnailColor};

    fn picture(side: u32) -> Option<Arc<RenderImage>> {
        render_image(&Thumbnail {
            width: side,
            height: side,
            rgba: vec![7; (side * side * 4) as usize],
            color: ThumbnailColor::Unmanaged,
        })
    }

    fn is_ready(cache: &mut ImageCache<u32>, key: u32) -> bool {
        matches!(cache.get(key), Picture::Ready(_))
    }

    #[test]
    fn colors_are_swapped_for_the_renderer() {
        let image = render_image(&Thumbnail {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 4],
            color: ThumbnailColor::Unmanaged,
        })
        .unwrap();
        assert_eq!(image.as_bytes(0).unwrap(), [3, 2, 1, 4]);
        let wrong = Thumbnail {
            width: 2,
            height: 2,
            rgba: vec![0; 4],
            color: ThumbnailColor::Unmanaged,
        };
        assert!(render_image(&wrong).is_none());
    }

    /// Room for four 10×10 pictures; two on screen survive any number of arrivals, and every
    /// picture that goes is handed back to be dropped by the renderer.
    #[test]
    fn memory_stays_within_the_limit_and_the_screen_keeps_its_pictures() {
        let mut cache = ImageCache::<u32>::new(1600);
        cache.begin(PanelKind::MediaBrowser);
        for key in [1, 2] {
            assert!(matches!(cache.get(key), Picture::Absent));
            cache.insert(key, picture(10));
        }
        for key in 3..40 {
            cache.insert(key, picture(10));
            assert!(cache.bytes <= 1600, "{} bytes", cache.bytes);
        }
        assert!(is_ready(&mut cache, 1) && is_ready(&mut cache, 2));
        let kept = cache.slots.len();
        assert_eq!(cache.take_released().len(), 39 - kept);
        assert!(cache.take_released().is_empty(), "handed out once");

        // Scrolled on, picture by picture: the ones looked at longest ago go.
        for key in 100..140 {
            cache.begin(PanelKind::MediaBrowser);
            assert!(!is_ready(&mut cache, key));
            cache.insert(key, picture(10));
            assert!(is_ready(&mut cache, key));
        }
        assert!(!cache.contains(1) && !cache.contains(2));
        assert!(cache.contains(139) && cache.contains(138));
    }

    #[test]
    fn more_on_screen_than_the_limit_never_asks_twice() {
        let mut cache = ImageCache::<u32>::new(1000);
        cache.begin(PanelKind::MediaBrowser);
        for key in 0..10 {
            let _ = cache.get(key);
        }
        for key in 0..10 {
            cache.insert(key, picture(10));
        }
        assert!((0..10).all(|k| cache.contains(k)));
        // Two panels showing different pictures keep both.
        cache.begin(PanelKind::Lanes);
        let _ = cache.get(50);
        cache.insert(50, picture(10));
        cache.begin(PanelKind::MediaBrowser);
        let _ = cache.get(51);
        cache.insert(51, picture(10));
        assert!(cache.contains(50) && cache.contains(51));
    }

    /// A picture redraws the panels that show its place, and no other.
    #[test]
    fn an_arrival_counts_for_the_panels_that_wait_for_it() {
        let mut cache = ImageCache::<u32>::new(1 << 20);
        let counts = |c: &ImageCache<u32>| {
            [PanelKind::MediaBrowser, PanelKind::Lanes, PanelKind::Shots].map(|p| c.arrivals(p))
        };
        cache.begin(PanelKind::MediaBrowser);
        let _ = (cache.get(1), cache.get(2));
        cache.begin(PanelKind::Lanes);
        let _ = cache.get(1);
        assert!(cache.arrive(2, picture(4)));
        assert_eq!(counts(&cache), [1, 0, 0]);
        assert!(cache.arrive(1, picture(4)));
        assert_eq!(counts(&cache), [2, 1, 0]);
        assert!(!cache.arrive(3, picture(4)), "made ahead of time");
        // Scrolled away meanwhile.
        cache.begin(PanelKind::MediaBrowser);
        assert!(!cache.arrive(2, picture(4)));
        assert_eq!(counts(&cache), [2, 1, 0]);
        assert!(cache.contains(3) && cache.contains(2), "kept all the same");
    }

    #[test]
    fn failures_are_remembered_and_replacements_released() {
        let mut cache = ImageCache::<u32>::new(1 << 20);
        cache.insert(1, None);
        assert!(matches!(cache.get(1), Picture::Failed));
        cache.insert(1, picture(4));
        assert!(is_ready(&mut cache, 1));
        cache.insert(1, picture(4));
        assert_eq!(cache.take_released().len(), 1, "the replaced picture");
        cache.remove(1);
        assert_eq!(cache.take_released().len(), 1);
        assert_eq!(cache.bytes, 0);
    }
}
