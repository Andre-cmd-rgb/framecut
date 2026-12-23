//! Title preparation: rasterized at the target size on a worker, bound by immutable snapshot.

use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use fc_render::PixelRect;
use fc_titles::{PixelFormat, Pixels, TitleCache, TitleImage, TitleSpec};

use super::{Program, ProgramId, Slot, TitleAsset, TitleId, crop_of};

/// Identity of a rasterized title: how it looks, at which size, with which fonts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TitleKey {
    pub appearance: Arc<str>,
    pub width: u32,
    pub height: u32,
    /// Bumped if the fonts could change while running (they are bundled today).
    pub font: u32,
}

/// A rasterized title as a plan reads it: its crop on the canvas and its premultiplied
/// Rec.709 RGBA16 pixels, row by row over the crop. Transparent outside the crop.
#[derive(Debug, Clone, Copy)]
pub struct TitleView<'a> {
    pub crop: PixelRect,
    pub pixels: &'a [u16],
    /// The image itself: the same `Arc` while the title and size stay the same, so a backend
    /// uploads it once.
    pub image: &'a Arc<TitleImage>,
}

/// The titles of one program at one size, as far as they are rasterized: an immutable
/// snapshot a frame plan reads without locks. Titles not ready yet, and titles that draw
/// nothing, have no view.
#[derive(Debug, Clone, Default)]
pub struct TitleBindings {
    program: ProgramId,
    width: u32,
    height: u32,
    /// [`TitlePrep::generation`] when made.
    generation: u64,
    images: Vec<Option<Arc<TitleImage>>>,
}

impl TitleBindings {
    /// No titles (a program without any, or before any is ready).
    pub fn empty() -> TitleBindings {
        TitleBindings::default()
    }

    /// The titles `slot` of `program` shows, rasterized on this thread unless `cache` holds
    /// them: for export, which waits for each title instead of drawing a frame without it.
    /// Holds no other titles, so a film with hundreds of them needs no more memory than the
    /// cache's budget.
    pub fn for_slot(
        program: &Program,
        slot: &Slot,
        width: u32,
        height: u32,
        cache: &TitleCache,
    ) -> TitleBindings {
        let mut images = vec![None; program.titles().len()];
        for id in slot.titles() {
            if let (Some(image), Some(asset)) = (images.get_mut(id.0 as usize), program.title(id)) {
                *image = Some(cache.get(&asset.spec, width, height, PixelFormat::Rgba16));
            }
        }
        TitleBindings {
            program: program.id(),
            width,
            height,
            generation: 0,
            images,
        }
    }

    /// Whether every title `slot` shows has its image (empty ones count).
    pub fn cover(&self, slot: &Slot) -> bool {
        slot.titles().all(|id| {
            self.program == slot.program
                && self.images.get(id.0 as usize).is_some_and(Option::is_some)
        })
    }

    pub fn program(&self) -> ProgramId {
        self.program
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn get(&self, id: TitleId) -> Option<TitleView<'_>> {
        let image = self.images.get(id.0 as usize)?.as_ref()?;
        if image.is_empty() {
            return None;
        }
        let Pixels::Rgba16(pixels) = &image.pixels else {
            return None;
        };
        Some(TitleView {
            crop: crop_of(image),
            pixels,
            image,
        })
    }

    /// Whether `id` has its image (an empty one counts, though it has no view).
    pub fn is_ready(&self, id: TitleId) -> bool {
        self.images.get(id.0 as usize).is_some_and(Option::is_some)
    }

    /// Whether every title of the program has its image (empty ones count).
    pub fn is_complete(&self) -> bool {
        self.images.iter().all(Option::is_some)
    }
}

/// Whose titles must stay resident while others are asked for: each holder pins its own set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleHolder {
    /// The worker that asks ahead: playback's decode thread, or an export.
    Ahead,
    /// The present thread, for the picture on screen.
    Screen,
    /// The present thread, for the halves of two pictures side by side.
    Left,
    Right,
}

#[derive(Debug)]
struct Job {
    key: TitleKey,
    spec: Arc<TitleSpec>,
}

/// One cursor over the immutable program assets. A whole-program request can exceed
/// the queue length without blocking the caller or dropping the last titles.
#[derive(Debug)]
struct Batch {
    titles: Arc<Vec<TitleAsset>>,
    next: usize,
    width: u32,
    height: u32,
    font: u32,
}

impl TitleKey {
    fn new(asset: &TitleAsset, width: u32, height: u32, font: u32) -> TitleKey {
        TitleKey {
            appearance: Arc::clone(&asset.appearance),
            width,
            height,
            font,
        }
    }
}

#[derive(Debug)]
struct Resident {
    image: Arc<TitleImage>,
    last_used: u64,
}

#[derive(Debug, Default)]
struct State {
    queue: VecDeque<Job>,
    queued: HashSet<TitleKey>,
    batch: Option<Batch>,
    resident: HashMap<TitleKey, Resident>,
    /// Keys the newest bindings of each [`TitleHolder`] use: never evicted.
    pinned: [HashSet<TitleKey>; 4],
    bytes: usize,
    clock: u64,
    generation: u64,
    shutdown: bool,
}

/// What asking for one title found.
enum Asked {
    Ready,
    /// Asked for now: wake the worker.
    Queued,
    /// Asked for before, or the queue is full (ask again once an image is ready).
    Waiting,
}

impl State {
    /// Replaces the titles `holder` keeps resident. Ones it asked for before, still waiting
    /// and wanted by nobody now (another size while the viewer is being resized), aren't
    /// rasterized any more.
    fn hold(&mut self, holder: TitleHolder, keys: HashSet<TitleKey>) {
        let before = std::mem::replace(&mut self.pinned[holder as usize], keys);
        let State {
            queue,
            queued,
            pinned,
            ..
        } = self;
        queue.retain(|job| {
            let keep = !before.contains(&job.key) || pinned.iter().any(|p| p.contains(&job.key));
            if !keep {
                queued.remove(&job.key);
            }
            keep
        });
    }

    fn ask(&mut self, key: TitleKey, asset: &TitleAsset) -> Asked {
        if self.resident.contains_key(&key) {
            return Asked::Ready;
        }
        if self.queued.contains(&key) || self.queue.len() >= MAX_QUEUED {
            return Asked::Waiting;
        }
        self.queued.insert(key.clone());
        self.queue.push_back(Job {
            key,
            spec: Arc::clone(&asset.spec),
        });
        Asked::Queued
    }

    fn next_job(&mut self) -> Option<Job> {
        // A specific deadline takes priority over the rest of a batch.
        if let Some(job) = self.queue.pop_front() {
            return Some(job);
        }
        let batch = self.batch.as_mut()?;
        while let Some(asset) = batch.titles.get(batch.next) {
            batch.next += 1;
            let key = TitleKey::new(asset, batch.width, batch.height, batch.font);
            if !self.resident.contains_key(&key) && self.queued.insert(key.clone()) {
                return Some(Job {
                    key,
                    spec: Arc::clone(&asset.spec),
                });
            }
        }
        self.batch = None;
        None
    }
}

/// Rasterizes a title at a size.
type Draw = dyn Fn(&TitleSpec, u32, u32) -> Arc<TitleImage> + Send + Sync;

struct Shared {
    state: Mutex<State>,
    work: Condvar,
    ready: Condvar,
    draw: Box<Draw>,
    budget: usize,
    on_ready: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Rasterizes titles at the target size on its own thread (`framecut-titles`), so title
/// layout, shaping, key serialization and cache locks stay off the decode and present
/// threads. Requests are deduplicated and bounded; finished images stay resident, the ones
/// the newest bindings use pinned, the rest evicted least recently used beyond the byte
/// budget. Dropping it stops and joins the worker.
pub struct TitlePrep {
    shared: Arc<Shared>,
    font: u32,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for TitlePrep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let st = self.shared.lock();
        f.debug_struct("TitlePrep")
            .field("resident", &st.resident.len())
            .field("queued", &st.queue.len())
            .field("bytes", &st.bytes)
            .finish()
    }
}

/// Requests waiting at most; more are dropped and asked for again as they come closer.
const MAX_QUEUED: usize = 32;

impl TitlePrep {
    /// A worker rasterizing through `cache` (shared with the app), keeping up to
    /// `budget_bytes` of unpinned images resident. `on_ready` is called on the worker after
    /// each image is ready, without locks held: wake whoever binds.
    pub fn new(
        cache: Arc<TitleCache>,
        budget_bytes: usize,
        on_ready: impl Fn() + Send + Sync + 'static,
    ) -> TitlePrep {
        let draw = move |spec: &TitleSpec, width, height| {
            cache.get(spec, width, height, PixelFormat::Rgba16)
        };
        TitlePrep::drawing_with(Box::new(draw), budget_bytes, on_ready)
    }

    fn drawing_with(
        draw: Box<Draw>,
        budget_bytes: usize,
        on_ready: impl Fn() + Send + Sync + 'static,
    ) -> TitlePrep {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            work: Condvar::new(),
            ready: Condvar::new(),
            draw,
            budget: budget_bytes,
            on_ready: Box::new(on_ready),
        });
        let worker = {
            let shared = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("framecut-titles".into())
                .spawn(move || work(&shared))
                .expect("spawn the title worker")
        };
        TitlePrep {
            shared,
            font: 0,
            worker: Some(worker),
        }
    }

    /// Asks for `title` of `program` at `width` × `height`. Returns whether it is ready
    /// already. Requests for a title queued or ready are ignored.
    pub fn request(&self, program: &Program, title: TitleId, width: u32, height: u32) -> bool {
        let Some(asset) = program.title(title) else {
            return false;
        };
        let key = TitleKey::new(asset, width, height, self.font);
        let mut st = self.shared.lock();
        let queued = match st.ask(key, asset) {
            Asked::Ready => return true,
            Asked::Queued => true,
            Asked::Waiting => false,
        };
        drop(st);
        if queued {
            self.shared.work.notify_one();
        }
        false
    }

    /// Asks for `titles` of `program` at `width` × `height` and binds the ones that are ready.
    /// They replace the set `holder` keeps resident, the ones still to come included, however
    /// many others are rasterized meanwhile. For playback, whose programs may hold more titles
    /// than fit in memory at once: bind only those in view.
    pub fn bind_titles(
        &self,
        holder: TitleHolder,
        program: &Program,
        titles: &[TitleId],
        width: u32,
        height: u32,
    ) -> TitleBindings {
        let mut images = vec![None; program.titles().len()];
        let mut pinned = HashSet::with_capacity(titles.len());
        let mut queued = false;
        let mut st = self.shared.lock();
        st.clock += 1;
        let now = st.clock;
        for &title in titles {
            let Some(asset) = program.title(title) else {
                continue;
            };
            let key = TitleKey::new(asset, width, height, self.font);
            pinned.insert(key.clone());
            match st.resident.get_mut(&key) {
                Some(r) => {
                    r.last_used = now;
                    images[title.0 as usize] = Some(Arc::clone(&r.image));
                }
                None => queued |= matches!(st.ask(key, asset), Asked::Queued),
            }
        }
        st.hold(holder, pinned);
        evict(&mut st, self.shared.budget, None);
        let generation = st.generation;
        drop(st);
        if queued {
            self.shared.work.notify_one();
        }
        TitleBindings {
            program: program.id(),
            width,
            height,
            generation,
            images,
        }
    }

    /// Asks for every title at this size. Supersedes any earlier batch and pins this
    /// set until the next bindings or batch. For playback prefer individual deadlines.
    pub fn request_all(&self, program: &Program, width: u32, height: u32) {
        let batch = Batch {
            titles: Arc::clone(&program.titles),
            next: 0,
            width,
            height,
            font: self.font,
        };
        let pinned = batch
            .titles
            .iter()
            .map(|asset| TitleKey::new(asset, width, height, self.font))
            .collect();
        let mut st = self.shared.lock();
        st.pinned[TitleHolder::Ahead as usize] = pinned;
        st.batch = Some(batch);
        evict(&mut st, self.shared.budget, None);
        drop(st);
        self.shared.work.notify_one();
    }

    /// The program's titles at the size, as far as they are ready, and pins them. Make new
    /// bindings when the program, the size or [`TitlePrep::generation`] changes.
    pub fn bindings(&self, program: &Program, width: u32, height: u32) -> TitleBindings {
        let keys: Vec<_> = program
            .titles()
            .iter()
            .map(|asset| TitleKey::new(asset, width, height, self.font))
            .collect();
        let pinned = keys.iter().cloned().collect();
        let mut st = self.shared.lock();
        st.clock += 1;
        let now = st.clock;
        st.pinned[TitleHolder::Ahead as usize] = pinned;
        evict(&mut st, self.shared.budget, None);
        let images = keys
            .iter()
            .map(|k| {
                let r = st.resident.get_mut(k)?;
                r.last_used = now;
                Some(Arc::clone(&r.image))
            })
            .collect();
        TitleBindings {
            program: program.id(),
            width,
            height,
            generation: st.generation,
            images,
        }
    }

    /// Keeps nothing resident for `holder` any more: its timeline closed.
    pub fn release(&self, holder: TitleHolder) {
        let mut st = self.shared.lock();
        st.hold(holder, HashSet::new());
        evict(&mut st, self.shared.budget, None);
    }

    /// Counts images made ready: bindings older than this may lack some.
    pub fn generation(&self) -> u64 {
        self.shared.lock().generation
    }

    /// Bytes of resident images.
    pub fn resident_bytes(&self) -> usize {
        self.shared.lock().bytes
    }

    /// Waits until nothing is queued or being rasterized, for tests and export preflight.
    pub fn wait_idle(&self) {
        let mut st = self.shared.lock();
        while (!st.queued.is_empty() || st.batch.is_some()) && !st.shutdown {
            st = self
                .shared
                .ready
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for TitlePrep {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.shared.work.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn work(shared: &Shared) {
    loop {
        let job = {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    st.queued.clear();
                    shared.ready.notify_all();
                    return;
                }
                if let Some(job) = st.next_job() {
                    break job;
                }
                // A batch can finish without a render when its images were resident.
                shared.ready.notify_all();
                st = shared.work.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        // Layout, shaping and rasterization, outside the lock.
        let image = draw_or_nothing(shared, &job);
        {
            let mut st = shared.lock();
            st.queued.remove(&job.key);
            st.clock += 1;
            let now = st.clock;
            st.bytes += image.byte_len();
            if let Some(old) = st.resident.insert(
                job.key,
                Resident {
                    image,
                    last_used: now,
                },
            ) {
                st.bytes -= old.image.byte_len();
            }
            // Even a single image larger than the budget must survive until it can bind.
            evict(&mut st, shared.budget, Some(now));
            st.generation += 1;
        }
        shared.ready.notify_all();
        (shared.on_ready)();
    }
}

/// The job's image. A title that can't be drawn (its text trips the shaper or rasterizer) is
/// left out: frames that show it would otherwise wait for it forever, and so would every title
/// after it.
fn draw_or_nothing(shared: &Shared, job: &Job) -> Arc<TitleImage> {
    let (width, height) = (job.key.width, job.key.height);
    let draw = || (shared.draw)(&job.spec, width, height);
    catch_unwind(AssertUnwindSafe(draw)).unwrap_or_else(|_| {
        log::error!("a title can't be drawn at {width}x{height}; frames go on without it");
        Arc::new(TitleImage {
            frame_width: width,
            frame_height: height,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            pixels: Pixels::Rgba16(Vec::new()),
        })
    })
}

/// Drops unpinned images, least recently used first, until within `budget`. Bindings that
/// still hold one keep its pixels alive.
fn evict(st: &mut State, budget: usize, newest: Option<u64>) {
    while st.bytes > budget {
        let oldest = st
            .resident
            .iter()
            .filter(|(k, r)| {
                Some(r.last_used) != newest && !st.pinned.iter().any(|p| p.contains(*k))
            })
            .min_by_key(|(_, r)| r.last_used)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest else { break };
        if let Some(r) = st.resident.remove(&key) {
            st.bytes -= r.image.byte_len();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use fc_titles::Template;

    use super::*;

    fn asset(text: &str) -> TitleAsset {
        let spec = TitleSpec::new(Template::CenteredTitle, [text]);
        TitleAsset {
            appearance: spec.appearance_key().into(),
            spec: Arc::new(spec),
        }
    }

    #[test]
    fn a_title_that_cannot_be_drawn_holds_up_nothing() {
        let cache = TitleCache::new(1 << 20);
        let draw = move |spec: &TitleSpec, width, height| {
            assert_ne!(spec.lines[0].text, "bad", "the shaper's bug");
            cache.get(spec, width, height, PixelFormat::Rgba16)
        };
        let (tx, ready) = mpsc::channel();
        let tx = Mutex::new(tx);
        let prep = TitlePrep::drawing_with(Box::new(draw), 1 << 20, move || {
            let _ = tx.lock().unwrap().send(());
        });
        let assets = [asset("bad"), asset("good")];
        let keys = assets.each_ref().map(|a| TitleKey::new(a, 320, 180, 0));
        {
            let mut st = prep.shared.lock();
            for (asset, key) in assets.iter().zip(&keys) {
                assert!(matches!(st.ask(key.clone(), asset), Asked::Queued));
            }
        }
        prep.shared.work.notify_one();
        for _ in 0..2 {
            let word = ready.recv_timeout(Duration::from_secs(10));
            word.expect("word that each is done");
        }
        prep.wait_idle();
        let st = prep.shared.lock();
        assert_eq!(
            keys.each_ref().map(|k| st.resident[k].image.is_empty()),
            [true, false]
        );
    }
}
