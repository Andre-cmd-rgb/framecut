//! The media catalog behind the media browser.
//!
//! Folders and files are imported by `fc-catalog`'s [`Importer`]: each clip is reported the
//! moment it is probed, with its recording day, input profile and proxy pairing. Thumbnails
//! come from its [`Thumbnailer`]. Both report on their own threads; small forwarding threads
//! block on those channels and pass events to the UI's channel, so nothing polls. Nothing here
//! looks at a file on the caller's thread: a disk or a network share may take seconds.
//!
//! Thumbnails are requested at background priority and promoted to visible priority when
//! their slot is on screen (see [`ThumbnailQueue::on_screen`]). How many of each are made at
//! once is decided in `work_shares.rs`: on battery only visible ones.
//!
//! Catalog entries use the project's [`MediaId`]s: a new original is registered with
//! `Project::add_media` and the catalog entry takes the same id. The project's media
//! references decide what a source is: its path, the user's choices for it and the identity of
//! its content. A file that is not that source never becomes its catalog entry
//! ([`Arrival::Changed`]), and [`Library::reconcile`] follows an undo.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

use fc_catalog::import::verification_preferences;
use fc_catalog::{
    Catalog, CatalogEntry, FailureKind, IdentityCheck, IdentityDifference, ImportControl,
    ImportEvent, ImportJob, ImportOptions, ImportedClip, Importer, PairingStatus, ProbeCache,
    SavedSource, SourceFile, SourceIdentity, ThumbnailEvent, ThumbnailPriority, ThumbnailSize,
    ThumbnailTicket, Thumbnailer,
};
use fc_color::ProfileRegistry;
use fc_core::{MediaId, Time};
use fc_media::ProviderRegistry;
use fc_power::{PowerProfile, Workers};
use fc_render::PlaneSetup;
use fc_timeline::Project;
use futures::channel::mpsc::UnboundedSender;

use crate::imports::failure_reason;
use crate::media::{Incomplete, MediaItem};
use crate::profiles::color_note;
use crate::relink::SourceNeeds;
use crate::work_shares::Asked;

/// What the catalog's workers report, forwarded to the UI.
#[derive(Debug)]
pub enum LibraryEvent {
    Import {
        /// The catalog generation the import started in; events from before the last
        /// [`Library::clear`] belong to another project and are dropped.
        generation: u64,
        /// The job it comes from; [`ON_DEMAND`] for a check of one clip's proxy.
        job: u64,
        event: ImportEvent,
    },
    Thumbnail(ThumbnailEvent),
}

/// The job number of proxy checks on demand, which belong to no import.
pub const ON_DEMAND: u64 = 0;

/// What a file that was read turned out to be for the project.
#[derive(Debug, PartialEq)]
pub enum Arrival {
    /// A new source: it was added to the project.
    New(MediaId),
    /// A source the project has.
    Known(MediaId),
    /// Another file, where a source of the project was. Nothing was taken from it.
    Changed(MediaId, Vec<IdentityDifference>),
    /// The footage of a source the project has, under another path. Nothing was added.
    Copy { of: MediaId, path: PathBuf },
}

/// The project's sources by path and by content, to recognize footage it already has. Read
/// from the project once per batch of files, not once per file.
#[derive(Debug, Default)]
pub struct Footage {
    by_path: HashMap<PathBuf, Vec<MediaId>>,
    by_content: HashMap<(u32, u64, String), MediaId>,
}

impl Footage {
    pub fn of(project: &Project) -> Footage {
        let mut footage = Footage::default();
        for m in project.media() {
            footage.add(
                m.id(),
                &m.path,
                SavedSource::from_metadata(&m.metadata).identity.as_ref(),
            );
        }
        footage
    }

    fn add(&mut self, id: MediaId, path: &Path, identity: Option<&SourceIdentity>) {
        self.by_path.entry(path.to_path_buf()).or_default().push(id);
        if let Some(i) = identity {
            self.by_content
                .entry((i.format, i.size, i.slices.clone()))
                .or_insert(id);
        }
    }

    fn find(&self, identity: Option<&SourceIdentity>) -> Option<MediaId> {
        let i = identity?;
        let content = (i.format, i.size, i.slices.clone());
        self.by_content.get(&content).copied()
    }
}

/// What an edit, an undo or a redo changed about the project's sources
/// ([`Library::reconcile`]).
#[derive(Debug, Default, PartialEq)]
pub struct Reconciled {
    /// Sources read another way now (another input profile).
    pub changed: HashSet<MediaId>,
    /// Sources that are another file now, or are back: their files have to be read.
    pub reread: Vec<MediaId>,
    /// Sources that left the project.
    pub gone: Vec<MediaId>,
}

/// Pending thumbnails, shared with the slots that show them so a slot that scrolls into view
/// can move its request to the front. Each ticket remembers whether it was moved already.
/// Keyed by media for posters, by [`HeadKey`] for frames at clips' in points.
pub struct ThumbnailQueue<K = MediaId>(Rc<RefCell<HashMap<K, (ThumbnailTicket, bool)>>>);

impl<K> Clone for ThumbnailQueue<K> {
    fn clone(&self) -> Self {
        ThumbnailQueue(Rc::clone(&self.0))
    }
}

impl<K> Default for ThumbnailQueue<K> {
    fn default() -> Self {
        ThumbnailQueue(Rc::default())
    }
}

impl<K> std::fmt::Debug for ThumbnailQueue<K> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbnailQueue")
            .field("pending", &self.0.borrow().len())
            .finish()
    }
}

impl<K: Copy + Eq + Hash> ThumbnailQueue<K> {
    /// The slot for `key` is on screen: render its thumbnail first, in any power profile.
    /// Called on every redraw of the slot; only the first call reaches the thumbnailer.
    pub fn on_screen(&self, key: K) {
        if let Some((t, promoted)) = self.0.borrow_mut().get_mut(&key)
            && !*promoted
        {
            t.set_priority(ThumbnailPriority::Visible);
            *promoted = true;
        }
    }

    pub fn is_pending(&self, key: K) -> bool {
        self.0.borrow().contains_key(&key)
    }

    fn insert(&self, key: K, ticket: ThumbnailTicket) {
        if let Some((old, _)) = self.0.borrow_mut().insert(key, (ticket, false)) {
            old.cancel();
        }
    }

    /// Ends the request for `key` if thumbnailer ticket `id` is the one pending for it, so a
    /// late answer to a replaced or cancelled request ends nothing.
    fn done(&self, key: K, id: u64) -> bool {
        let mut map = self.0.borrow_mut();
        if map.get(&key).is_some_and(|(t, _)| t.id() == id) {
            map.remove(&key);
            true
        } else {
            false
        }
    }

    /// Takes the request the thumbnailer answered with ticket `id`, if it is one of these.
    fn take_ticket(&self, id: u64) -> Option<K> {
        let mut map = self.0.borrow_mut();
        let key = map
            .iter()
            .find(|(_, (t, _))| t.id() == id)
            .map(|(k, _)| *k)?;
        map.remove(&key);
        Some(key)
    }

    fn cancel(&self, key: K) {
        if let Some((t, _)) = self.0.borrow_mut().remove(&key) {
            t.cancel();
        }
    }

    fn cancel_where(&self, which: impl Fn(&K) -> bool) {
        self.0.borrow_mut().retain(|k, (t, _)| {
            let goes = which(k);
            if goes {
                t.cancel();
            }
            !goes
        });
    }

    fn cancel_all(&self) {
        for (_, (t, _)) in self.0.borrow_mut().drain() {
            t.cancel();
        }
    }
}

/// A frame at a clip's in point: the media and the clip's source time.
pub type HeadKey = (MediaId, Time);

/// Frames at clips' in points are drawn small: at the head of timeline clips and in the Color
/// page's shot strip.
const HEAD_FRAME_SIZE: ThumbnailSize = ThumbnailSize {
    max_width: 256,
    max_height: 144,
};

/// Where source time `source_in` sits on `entry`'s own clock, for the thumbnailer: source time
/// zero is the original's first presentation time (camera proxies share that clock).
pub fn head_frame_time(entry: &CatalogEntry, source_in: Time) -> Time {
    let start = entry
        .original
        .video()
        .and_then(|(s, _)| s.start)
        .unwrap_or(Time::ZERO);
    start + source_in
}

/// The catalog, its importer and thumbnailer.
pub struct Library {
    pub catalog: Catalog,
    importer: Importer,
    thumbnailer: Thumbnailer,
    profiles: Arc<ProfileRegistry>,
    thumbnails: ThumbnailQueue,
    /// Frames at clips' in points, asked for by the timeline and the shot strip.
    heads: ThumbnailQueue<HeadKey>,
    events: UnboundedSender<LibraryEvent>,
    power: PowerProfile,
    verifying: HashSet<MediaId>,
    /// Jobs of the current project that have not reported `Finished`.
    jobs: HashMap<u64, ImportControl>,
    last_job: u64,
    /// Files they may read at once, all jobs together.
    import_workers: u16,
    /// Hears how many jobs there are.
    asked: Option<UnboundedSender<Asked>>,
    /// Bumped by [`Library::clear`]; running imports of an older generation stop.
    generation: Arc<AtomicU64>,
}

impl std::fmt::Debug for Library {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Library")
            .field("entries", &self.catalog.len())
            .field("thumbnails", &self.thumbnails)
            .finish()
    }
}

/// `<cache dir>/Framecut`: probe and thumbnail caches. Safe to delete.
pub fn cache_dir() -> Option<PathBuf> {
    crate::paths::cache_dir()
}

impl Library {
    /// `cache`: where probe results and thumbnails are kept (`None` keeps nothing).
    pub fn new(
        providers: ProviderRegistry,
        power: &PowerProfile,
        events: UnboundedSender<LibraryEvent>,
        cache: Option<&Path>,
    ) -> Library {
        let profiles = Arc::new(ProfileRegistry::with_builtins());
        let probes = cache.map_or_else(ProbeCache::disabled, ProbeCache::new);
        let importer = Importer::new(providers.clone(), Arc::clone(&profiles), probes);
        let (thumbnailer, results) = Thumbnailer::new(providers, cache, power);
        forward("framecut-thumbnail-events", results, events.clone(), |e| {
            LibraryEvent::Thumbnail(e)
        });
        Library {
            catalog: Catalog::new(),
            importer,
            thumbnailer,
            profiles,
            thumbnails: ThumbnailQueue::default(),
            heads: ThumbnailQueue::default(),
            events,
            power: *power,
            verifying: HashSet::new(),
            jobs: HashMap::new(),
            last_job: ON_DEMAND,
            import_workers: power.background_threads,
            asked: None,
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn profiles(&self) -> &ProfileRegistry {
        &self.profiles
    }

    pub fn thumbnails(&self) -> &ThumbnailQueue {
        &self.thumbnails
    }

    pub fn head_frames(&self) -> &ThumbnailQueue<HeadKey> {
        &self.heads
    }

    /// Whether `media`'s proxy is having its timestamps checked right now (on demand).
    pub fn is_verifying(&self, media: MediaId) -> bool {
        self.verifying.contains(&media)
    }

    /// For looking files up off this thread: relinking, checks before an export.
    pub fn importer(&self) -> &Importer {
        &self.importer
    }

    /// Imports folders (with subfolders) and files in the background, as one job. Returns its
    /// number.
    pub fn import(&mut self, paths: Vec<PathBuf>) -> u64 {
        let job = self
            .importer
            .import_paths(paths, &self.power, ImportOptions::default());
        self.follow(job)
    }

    /// Reads the project's own source `files` in the background as one job, looking at their
    /// content again so that another file at a source's path is noticed.
    pub fn read_sources(&mut self, files: Vec<PathBuf>) -> Option<u64> {
        if files.is_empty() {
            return None;
        }
        let options = ImportOptions {
            recheck_content: true,
            ..ImportOptions::default()
        };
        let job = self.importer.import_files(files, &self.power, options);
        Some(self.follow(job))
    }

    /// Whether sources of this project are being read or their proxies checked.
    pub fn is_importing(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Stops `job`: what it read already stays. It still reports `Finished`.
    pub fn cancel(&self, job: u64) {
        if let Some(control) = self.jobs.get(&job) {
            control.cancel();
        }
    }

    /// `job` reported `Finished`.
    pub fn job_finished(&mut self, job: u64) {
        self.jobs.remove(&job);
        self.jobs_changed();
    }

    /// An import started or ended.
    fn jobs_changed(&self) {
        if let Some(asked) = &self.asked {
            let jobs = u16::try_from(self.jobs.len()).unwrap_or(u16::MAX);
            // Nobody listens any more only when Framecut is ending.
            let _ = asked.unbounded_send(Asked::Imports(jobs));
        }
        self.share_imports();
    }

    /// Imports divide what they may use evenly. Each keeps at least one worker.
    fn share_imports(&self) {
        let jobs = u16::try_from(self.jobs.len()).unwrap_or(u16::MAX);
        for control in self.jobs.values() {
            control.set_workers(self.import_workers / jobs);
        }
    }

    fn follow(&mut self, job: ImportJob) -> u64 {
        self.last_job += 1;
        let id = self.last_job;
        self.jobs.insert(id, job.control());
        self.jobs_changed();
        let tx = self.events.clone();
        let current = Arc::clone(&self.generation);
        let generation = current.load(Ordering::Acquire);
        let spawned = std::thread::Builder::new()
            .name("framecut-import-events".into())
            .spawn(move || {
                // The job lives here until its last event; the channel closes after
                // `Finished`. If the UI goes away or another project opens first, dropping the
                // job cancels the rest.
                for event in job.events().iter() {
                    if current.load(Ordering::Acquire) != generation {
                        break;
                    }
                    let e = LibraryEvent::Import {
                        generation,
                        job: id,
                        event,
                    };
                    if tx.unbounded_send(e).is_err() {
                        break;
                    }
                }
            });
        if let Err(e) = spawned {
            log::error!("cannot follow the import: {e}");
            // Nothing will report for it: say so as the job would have.
            let failed = |event| {
                let _ = self.events.unbounded_send(LibraryEvent::Import {
                    generation,
                    job: id,
                    event,
                });
            };
            failed(ImportEvent::Failed {
                path: PathBuf::new(),
                kind: fc_catalog::FailureKind::Internal,
                error: e.to_string(),
            });
            failed(ImportEvent::Finished(Default::default()));
        }
        id
    }

    /// Takes a clip that was read: refreshes the project's sources at its path, or registers
    /// it as a new one. A file that is not the source the project knows changes nothing, and
    /// neither does a copy of footage it has (`footage`, which learns the new ones). Without
    /// `adding`, a file that is none of the project's sources (any more) is ignored.
    pub fn add_clip(
        &mut self,
        project: &mut Project,
        footage: &mut Footage,
        clip: ImportedClip,
        adding: bool,
    ) -> Vec<Arrival> {
        let path = clip.path().to_path_buf();
        let there = footage.by_path.get(&path);
        let known: Vec<(MediaId, SavedSource)> = there
            .into_iter()
            .flatten()
            .filter_map(|id| project.media_ref(*id))
            .map(|m| (m.id(), SavedSource::from_metadata(&m.metadata)))
            .collect();
        if known.is_empty() {
            if !adding {
                return Vec::new();
            }
            if let Some(of) = footage.find(clip.original.identity())
                && self.is_copy(project, of, &clip)
            {
                return vec![Arrival::Copy { of, path }];
            }
            let id = project.add_media(&path);
            footage.add(id, &path, clip.original.identity());
            self.place(id, clip, SavedSource::default());
            return vec![Arrival::New(id)];
        }
        let mut out = Vec::with_capacity(known.len());
        for (id, saved) in known {
            let found = clip.original.identity();
            if let Some(IdentityCheck::Changed(differences)) =
                saved.identity.as_ref().map(|i| i.check(found))
            {
                self.forget(id);
                out.push(Arrival::Changed(id, differences));
                continue;
            }
            self.place(id, clip.clone(), saved);
            out.push(Arrival::Known(id));
        }
        out
    }

    /// Whether `clip`, whose identity is that of the source `of`, is its footage. Files of
    /// sound can look like each other without being the same (the stems of one mix), so one is
    /// only taken for a source the project is missing, of the same name.
    fn is_copy(&self, project: &Project, of: MediaId, clip: &ImportedClip) -> bool {
        let distinctive = clip
            .original
            .identity()
            .is_some_and(SourceIdentity::is_distinctive);
        distinctive
            || self.catalog.get(of).is_none()
                && project
                    .media_ref(of)
                    .is_some_and(|m| m.path.file_name() == clip.path().file_name())
    }

    /// Makes `clip` the catalog's entry for the project's source `id`, read as `saved` says.
    pub fn place(&mut self, id: MediaId, clip: ImportedClip, saved: SavedSource) {
        // A proxy check still running is about the file before.
        self.verifying.remove(&id);
        let placed = if self.catalog.get(id).is_some() {
            self.catalog.relink(id, clip).map(|_| ())
        } else {
            self.catalog.insert(id, clip)
        };
        if let Err(e) = placed {
            log::error!("the catalog refused {id}: {e}");
            return;
        }
        if let Some(o) = self.catalog.overrides_mut(id) {
            *o = saved.overrides;
        }
    }

    /// The source `id` has no usable file: whatever is shown or played for it stops.
    pub fn forget(&mut self, id: MediaId) {
        self.catalog.remove(id);
        self.verifying.remove(&id);
        self.cancel_pictures(id);
    }

    /// Withdraws the thumbnails asked for `id`: they would show what it was before.
    pub fn cancel_pictures(&self, id: MediaId) {
        self.thumbnails.cancel(id);
        self.heads.cancel_where(|k| k.0 == id);
    }

    /// Follows an edit, an undo or a redo that touched the sources `ids`: whether they are in
    /// the project, which file each one is, and the user's choices for it. A source that is
    /// another file now is forgotten until it is read again.
    pub fn reconcile(&mut self, project: &mut Project, ids: &[MediaId]) -> Reconciled {
        let mut out = Reconciled::default();
        for &id in ids {
            let Some(m) = project.media_ref(id) else {
                self.forget(id);
                out.gone.push(id);
                continue;
            };
            let saved = SavedSource::from_metadata(&m.metadata);
            // Without an entry its file could not be used, or was another one than the project
            // knew: that may be different now.
            let entry = self.catalog.get(id).filter(|e| {
                let other = saved
                    .identity
                    .as_ref()
                    .is_some_and(|i| matches!(i.check(e.identity()), IdentityCheck::Changed(_)));
                e.path() == m.path && !other
            });
            let Some(entry) = entry else {
                self.forget(id);
                out.reread.push(id);
                continue;
            };
            if entry.overrides != saved.overrides {
                out.changed.insert(id);
                if let Some(o) = self.catalog.overrides_mut(id) {
                    *o = saved.overrides;
                }
            }
            // What the catalog measured since the step was made went back too.
            if let Some(entry) = self.catalog.get(id) {
                sync_media_ref(project, entry);
            }
        }
        out
    }

    /// Asks for `media`'s thumbnail unless one is already on its way. It waits at background
    /// priority until [`ThumbnailQueue::on_screen`] promotes it. Returns whether one can come.
    pub fn request_thumbnail(&self, media: MediaId) -> bool {
        if self.thumbnails.is_pending(media) {
            return true;
        }
        match self
            .catalog
            .thumbnail_spec(media, &self.profiles, None, ThumbnailSize::DEFAULT)
        {
            Ok(spec) => {
                let ticket = self
                    .thumbnailer
                    .request(spec, ThumbnailPriority::Background);
                self.thumbnails.insert(media, ticket);
                true
            }
            Err(e) => {
                log::warn!("no thumbnail for {media}: {e}");
                false
            }
        }
    }

    /// Asks for the frame at source time `key.1` of media `key.0` unless it is on its way.
    /// It waits at background priority until [`ThumbnailQueue::on_screen`] promotes it.
    pub fn request_head_frame(&self, key: HeadKey) -> Result<(), String> {
        if self.heads.is_pending(key) {
            return Ok(());
        }
        let (media, source_in) = key;
        let at = self
            .catalog
            .get(media)
            .map(|e| head_frame_time(e, source_in))
            .ok_or_else(|| format!("no catalog entry for {media}"))?;
        let spec = self
            .catalog
            .thumbnail_spec(media, &self.profiles, Some(at), HEAD_FRAME_SIZE)
            .map_err(|e| e.to_string())?;
        let ticket = self
            .thumbnailer
            .request(spec, ThumbnailPriority::Background);
        self.heads.insert(key, ticket);
        Ok(())
    }

    /// The thumbnailer answered `ticket`: the head frame it was for, if it was one.
    pub fn head_frame_finished(&self, ticket: u64) -> Option<HeadKey> {
        self.heads.take_ticket(ticket)
    }

    /// A poster arrived (or failed) under thumbnailer ticket `ticket`. Returns whether it is
    /// the one asked for in this project (results of requests cancelled by [`Library::clear`]
    /// or replaced since are not).
    pub fn thumbnail_finished(&self, media: MediaId, ticket: u64) -> bool {
        self.thumbnails.done(media, ticket)
    }

    /// Whether an import event belongs to the current project.
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    /// Checks `media`'s proxy timestamps now, on a thread, when the import left it for later
    /// (on battery). The result arrives as an import `Verified` event.
    pub fn verify_on_demand(&mut self, media: MediaId) {
        let Some(entry) = self.catalog.get(media) else {
            return;
        };
        let Some(pairing) = entry.proxy.clone().filter(|p| p.needs_verification()) else {
            return;
        };
        if !self.verifying.insert(media) {
            return;
        }
        let original = entry.original.clone();
        let importer = self.importer.clone();
        let prefs = verification_preferences(&self.power);
        let tx = self.events.clone();
        let generation = self.generation.load(Ordering::Acquire);
        let spawned = std::thread::Builder::new()
            .name("framecut-verify".into())
            .spawn(move || {
                let (original, pairing) = importer.verify_pairing(&original, &pairing, &prefs);
                let _ = tx.unbounded_send(LibraryEvent::Import {
                    generation,
                    job: ON_DEMAND,
                    event: ImportEvent::Verified {
                        original: Box::new(original),
                        pairing: Box::new(pairing),
                    },
                });
            });
        if spawned.is_err() {
            self.verifying.remove(&media);
        }
    }

    pub fn verification_done(&mut self, media: MediaId) {
        self.verifying.remove(&media);
    }

    /// Running imports check proxies or leave that for later, as the new profile says.
    pub fn set_power_profile(&mut self, power: &PowerProfile) {
        self.power = *power;
        for control in self.jobs.values() {
            control.set_power_profile(power);
        }
    }

    /// How many thumbnails are made, and files read by all imports together, at once from now
    /// on (see `work_shares.rs`). Every import keeps one.
    pub fn set_workers(&mut self, thumbnails: Workers, imports: u16) {
        self.thumbnailer.set_workers(thumbnails);
        self.import_workers = imports;
        self.share_imports();
    }

    /// Tells `asked` what there is to do, now and whenever that changes.
    pub fn follow_demand(&mut self, asked: &UnboundedSender<Asked>) {
        let thumbnails = asked.clone();
        self.thumbnailer.on_demand(move |workers| {
            // Nobody listens any more only when Framecut is ending.
            let _ = thumbnails.unbounded_send(Asked::Thumbnails(workers));
        });
        self.asked = Some(asked.clone());
        self.jobs_changed();
    }

    /// Forgets every entry (another project was opened).
    pub fn clear(&mut self) {
        self.thumbnails.cancel_all();
        self.heads.cancel_all();
        self.thumbnailer.cancel_background();
        self.catalog = Catalog::new();
        self.verifying.clear();
        self.generation.fetch_add(1, Ordering::AcqRel);
        // Their threads would notice at the next clip, which may be far off on a slow disk.
        for (_, control) in self.jobs.drain() {
            control.cancel();
        }
        self.jobs_changed();
    }
}

fn forward<T: Send + 'static>(
    name: &str,
    from: Receiver<T>,
    to: UnboundedSender<LibraryEvent>,
    wrap: fn(T) -> LibraryEvent,
) {
    let spawned = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            while let Ok(e) = from.recv() {
                if to.unbounded_send(wrap(e)).is_err() {
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        log::error!("cannot start {name}: {e}");
    }
}

/// What the media browser says about a clip's proxy.
pub fn proxy_status(entry: &CatalogEntry) -> String {
    if entry.video().is_none() {
        return "Audio".into();
    }
    let Some(proxy) = &entry.proxy else {
        return "No proxy".into();
    };
    if entry.overrides.disable_proxy {
        return "Proxy off".into();
    }
    match proxy.status() {
        PairingStatus::Verified => "Camera proxy",
        PairingStatus::Unverified => "Proxy unchecked",
        PairingStatus::NotUsable(_) => "Proxy not usable",
    }
    .into()
}

/// What a [`proxy_status`] means for preview, for tooltips; `None` when the proxy is used.
pub fn proxy_status_help(status: &str) -> Option<&'static str> {
    Some(match status {
        "Proxy unchecked" => "The original plays until the proxy's timestamps are checked",
        "Proxy not usable" => "The proxy does not match the original, so the original plays",
        "Proxy off" => "The proxy is turned off for this clip, so the original plays",
        "No proxy" => "No camera proxy was found, so the original plays",
        _ => return None,
    })
}

/// Why preview shows `entry`'s original while camera proxies are preferred, in a few words
/// for the status bar. `checking`: an import or an on-demand check is reading its timestamps
/// right now.
pub fn original_note(entry: &CatalogEntry, checking: bool) -> Option<&'static str> {
    entry.video()?;
    let Some(proxy) = &entry.proxy else {
        return Some("no proxy");
    };
    if entry.overrides.disable_proxy {
        return Some("proxy off");
    }
    match proxy.status() {
        PairingStatus::Verified => None,
        PairingStatus::Unverified if checking => Some("proxy being checked"),
        PairingStatus::Unverified => Some("proxy not checked yet"),
        PairingStatus::NotUsable(_) => Some("proxy not usable"),
    }
}

/// Why `file` can't be part of a film though it could be read, in plain words. Better said when
/// it is imported than when the film is done.
///
/// `used` says what the timeline uses of it if the project has it already, and `None` if not. It
/// is asked only when it matters. A photo came in once as a clip of one frame, which stays; and
/// how pictures nobody sees are stored doesn't matter to a film that plays only the sound.
pub fn unusable(file: &SourceFile, used: impl FnOnce() -> Option<SourceNeeds>) -> Option<String> {
    let why = unplayable(file);
    if file.description.photo {
        return (why.is_some() || used().is_none())
            .then(|| "Photos can't be used in a film yet.".into());
    }
    let sound = file.description.audio();
    let plays = sound.is_some_and(|(_, sound)| !sound.sample_format.is_empty());
    why.filter(|_| !(plays && used().is_some_and(|n| n.audio && !n.video)))
}

/// Neither the viewer nor an export draws pictures stored the way those of `file` are, or nothing
/// decodes its sound.
fn unplayable(file: &SourceFile) -> Option<String> {
    let desc = &file.description;
    match (desc.video(), desc.audio()) {
        (Some((_, video)), _) if PlaneSetup::for_layout(&video.pixel).is_some() => None,
        // Nothing of them is there to tell, only the header.
        (Some((_, video)), _) if video.pixel.bit_depth == 0 && desc.cut_off().is_some() => {
            Some(failure_reason(Some(FailureKind::Damaged)).into())
        }
        (Some((stream, video)), _) => {
            let kind = match &video.pixel {
                p if p.alpha => "they have transparent parts".to_string(),
                p if p.bit_depth == 0 => stream.codec.clone(),
                p => format!("{}, {}", stream.codec, p.format),
            };
            Some(format!(
                "Framecut can't show its kind of pictures yet ({kind}). Convert it to ProRes 422 \
                 or H.264 first."
            ))
        }
        (None, Some((stream, sound))) if sound.sample_format.is_empty() => Some(format!(
            "Framecut can't play its kind of sound yet ({}). Convert it to WAV or AAC first.",
            stream.codec
        )),
        (None, _) => None,
    }
}

/// Whether `file` ends before it should.
pub(crate) fn incomplete(file: &SourceFile) -> Option<Incomplete> {
    let desc = &file.description;
    desc.cut_off()?;
    let kept = file.kept();
    Some(Incomplete {
        until: kept.or_else(|| file.duration()).unwrap_or_default(),
        whole: file.declared_duration(),
        only_sound: file.video().is_some_and(|(s, _)| s.cut_off.is_none()),
        // What is complete all the same lacks nothing but sound.
        no_sound: kept.is_none() || desc.audio().is_none() && desc.has_lost_sound(),
    })
}

/// The browser's view of a catalog entry.
pub fn media_item(entry: &CatalogEntry, profiles: &ProfileRegistry) -> MediaItem {
    let has_video = entry.video().is_some();
    let day = if has_video {
        entry.recording_date().map(|d| d.to_string())
    } else {
        // Music and voice recordings rarely carry a date, and their files' dates say little.
        Some(crate::media::SOUND_DAY.to_string())
    };
    MediaItem {
        duration: entry.duration(),
        incomplete: incomplete(&entry.original),
        day: day.unwrap_or_else(|| crate::media::UNKNOWN_DAY.to_string()),
        proxy_status: proxy_status(entry),
        has_video,
        has_audio: entry.original.description.audio().is_some(),
        color: color_note(&entry.profile_diagnosis(profiles), profiles),
        ..MediaItem::new(entry.id, entry.path())
    }
}

/// Recording order within a day: time of day when known, then file name.
pub fn recording_order(entry: Option<&CatalogEntry>, name: &str) -> (u32, String) {
    let seconds = entry
        .and_then(|e| e.recorded.as_ref())
        .and_then(|r| r.seconds_of_day)
        .unwrap_or(u32::MAX);
    (seconds, name.to_string())
}

/// Copies what the project should remember about a source from the catalog into its media
/// reference: length, the paired proxy, the user's choices and the identity of its content.
/// Returns whether the user's choices changed (the project then has unsaved changes). The rest
/// is read from the files again whenever the project is opened: filling it in is no change of
/// the user's, and must not make a project ask to be saved that was only opened. An identity
/// that could not be compared with the saved one never replaces it: whoever accepts another
/// file writes its identity.
pub fn sync_media_ref(project: &mut Project, entry: &CatalogEntry) -> bool {
    let Some(old) = project.media_ref(entry.id) else {
        return false;
    };
    let mut m = old.clone();
    m.duration = entry.duration();
    m.proxy = entry
        .proxy
        .as_ref()
        .filter(|p| p.issues.is_empty())
        .map(|p| p.path.clone());
    let measured = m != *old;
    let before = SavedSource::from_metadata(&old.metadata);
    let chosen = before.overrides != entry.overrides;
    let mut saved = entry.saved();
    if before
        .identity
        .is_some_and(|known| known.check(entry.identity()) != IdentityCheck::Same)
    {
        saved.identity = None;
    }
    let remembered = saved.write_metadata(&mut m.metadata);
    if (measured || remembered)
        && let Some(slot) = project.media_mut(entry.id)
    {
        *slot = m;
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, footage, importer, profiles, write_clip};
    use fc_catalog::UserOverrides;
    use fc_core::{IdAllocator, Time};

    fn entry(name: &str) -> Option<CatalogEntry> {
        let dir = footage()?;
        let clip = importer()
            .import_clip(&dir.join(name), Some(&dir.join("Proxy").join(name)))
            .unwrap();
        let mut c = Catalog::new();
        let id = c.add(clip, &mut IdAllocator::new());
        c.get(id).cloned()
    }

    #[test]
    fn browser_items_from_real_clips() {
        let Some(e) = entry("A001_06150832_C075.mov") else {
            return;
        };
        let item = media_item(&e, &profiles());
        assert_eq!(item.name, "A001_06150832_C075");
        assert_eq!(item.duration, e.duration());
        assert!(item.duration.unwrap() > Time::from_secs_int(6));
        // Dated from the clip (tags or camera clip name), not the copy's file time.
        assert!(item.day.ends_with("-06-15"), "{}", item.day);
        // Without decoding, the proxy's timestamps are still to be checked.
        assert_eq!(item.proxy_status, "Proxy unchecked");
        assert!(proxy_status_help(&item.proxy_status).is_some());
        // The status bar says why the original plays.
        assert_eq!(original_note(&e, true), Some("proxy being checked"));
        assert_eq!(original_note(&e, false), Some("proxy not checked yet"));
        let mut off = e.clone();
        off.overrides.disable_proxy = true;
        assert_eq!(original_note(&off, false), Some("proxy off"));
        let mut none = e.clone();
        none.proxy = None;
        assert_eq!(original_note(&none, true), Some("no proxy"));
        // Head frames are asked for on the file's own clock.
        let start = e
            .original
            .video()
            .and_then(|(s, _)| s.start)
            .unwrap_or(Time::ZERO);
        let two = Time::from_secs_int(2);
        assert_eq!(head_frame_time(&e, two), start + two);
        // An anamorphic proxy that shows the same picture pairs like any other.
        let Some(anamorphic) = entry("A001_07201956_C119.mov") else {
            return;
        };
        assert_eq!(proxy_status(&anamorphic), "Proxy unchecked");
    }

    #[test]
    fn proxy_states_are_explained() {
        for status in [
            "Proxy unchecked",
            "Proxy not usable",
            "Proxy off",
            "No proxy",
        ] {
            assert!(
                proxy_status_help(status).is_some_and(|h| h.contains("original plays")),
                "{status}"
            );
        }
        assert_eq!(proxy_status_help("Camera proxy"), None);
        assert_eq!(proxy_status_help("Audio"), None);
    }

    /// What neither the viewer nor an export can draw or play is refused when it is read, not
    /// when the film is done.
    #[test]
    fn files_nothing_could_show_are_refused_with_the_reason() {
        use fc_media::{ChromaSubsampling, StreamKind};
        let dir = TempDir::new("unusable");
        let path = dir.path().join("clip.mov");
        write_clip(&path, &SampleClip::default());
        let new = || None;
        let whole = importer().import_clip(&path, None).unwrap().original;
        assert_eq!(unusable(&whole, new), None);

        let with = |change: &dyn Fn(&mut fc_media::PixelLayout)| {
            let mut file = whole.clone();
            for s in &mut file.description.streams {
                if let StreamKind::Video(v) = &mut s.kind {
                    change(&mut v.pixel);
                }
            }
            unusable(&file, new).expect("refused")
        };
        // ProRes 4444 with an alpha channel, and RGB as screen recorders write it.
        assert!(with(&|p| p.alpha = true).contains("transparent"));
        let rgb = with(&|p| {
            p.format = "bgr24".into();
            p.chroma = ChromaSubsampling::None;
        });
        assert!(rgb.contains("bgr24") && rgb.contains("Convert it"), "{rgb}");
        // A codec nothing decodes has no format to speak of.
        assert!(with(&|p| p.bit_depth = 0).contains("(prores)"));
        // Neither has one of which only the file's header was copied.
        let mut header = whole.clone();
        for s in &mut header.description.streams {
            s.cut_off = Some(Time::ZERO);
            if let StreamKind::Video(v) = &mut s.kind {
                v.pixel.bit_depth = 0;
                v.pixel.format = "unknown".into();
            }
        }
        let why = unusable(&header, new).expect("refused");
        assert!(why.contains("incomplete"), "{why}");

        let mut sound = whole.clone();
        let is_sound = |k: &StreamKind| matches!(k, StreamKind::Audio(_));
        sound.description.streams.retain(|s| is_sound(&s.kind));
        assert_eq!(unusable(&sound, new), None);
        if let StreamKind::Audio(a) = &mut sound.description.streams[0].kind {
            a.sample_format.clear();
        }
        assert!(unusable(&sound, new).is_some_and(|why| why.contains("sound")));
    }

    /// Whatever its format: an import takes no photo. A project that has one from before keeps it.
    #[test]
    fn photos_are_refused_unless_the_project_has_them() {
        let dir = TempDir::new("photos");
        let read = |name: &str| importer().import_clip(&dir.path().join(name), None);
        // Two rows of two pixels.
        let bmp = [
            &b"BM\x46\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x02\0\0\0\x02\0\0\0\x01\0\x18\0"[..],
            &[0; 40],
        ]
        .concat();
        std::fs::write(dir.path().join("photo.bmp"), bmp).unwrap();
        let mut photo = read("photo.bmp").unwrap().original;
        let refused = Some("Photos can't be used in a film yet.".to_string());
        assert_eq!(unusable(&photo, || None), refused);
        // Pictures stored so were never shown.
        assert_eq!(unusable(&photo, || Some(SourceNeeds::default())), refused);

        // One frame of film is a film, and as good as a JPEG is to one that has it already.
        let one = SampleClip {
            frames: 1,
            ..SampleClip::default()
        };
        write_clip(&dir.path().join("frame.mov"), &one);
        let frame = read("frame.mov").unwrap().original;
        assert_eq!(unusable(&frame, || None), None);
        photo.description.streams = frame.description.streams;
        assert_eq!(unusable(&photo, || None), refused);
        assert_eq!(unusable(&photo, || Some(SourceNeeds::default())), None);
    }

    /// Pictures that can't be drawn are no reason to take the sound from a film that plays it.
    #[test]
    fn a_source_used_for_its_sound_needs_no_pictures() {
        use fc_media::StreamKind;
        let dir = TempDir::new("sound-only");
        let path = dir.path().join("clip.mov");
        write_clip(&path, &SampleClip::default());
        let mut file = importer().import_clip(&path, None).unwrap().original;
        for s in &mut file.description.streams {
            if let StreamKind::Video(v) = &mut s.kind {
                v.pixel.alpha = true;
            }
        }
        let used = |video, audio| {
            let needs = SourceNeeds {
                video,
                audio,
                until: Time::ZERO,
            };
            unusable(&file, || Some(needs)).is_none()
        };
        let plays = [
            used(false, true),
            used(true, true),
            used(true, false),
            used(false, false),
        ];
        assert_eq!(plays, [true, false, false, false]);
    }

    /// One clip that was read, taken into the project as an import does.
    fn added(
        library: &mut Library,
        project: &mut Project,
        footage: &mut Footage,
        clip: ImportedClip,
    ) -> Arrival {
        let mut arrivals = library.add_clip(project, footage, clip, true);
        assert_eq!(arrivals.len(), 1);
        let arrival = arrivals.remove(0);
        if let Arrival::New(id) | Arrival::Known(id) = &arrival {
            sync_media_ref(project, library.catalog.get(*id).unwrap());
        }
        arrival
    }

    fn library() -> Library {
        let (tx, _) = futures::channel::mpsc::unbounded();
        let power = fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        );
        Library::new(crate::testing::registry(), &power, tx, None)
    }

    fn read(path: &Path) -> ImportedClip {
        importer().relink_clip(path).unwrap()
    }

    fn identity(p: &Project, id: MediaId) -> SourceIdentity {
        let m = p.media_ref(id).unwrap();
        SavedSource::from_metadata(&m.metadata).identity.unwrap()
    }

    /// A file at a source's path is only that source while its content is: another one takes
    /// nothing over, neither in the catalog nor in the project.
    #[test]
    fn sources_are_known_by_content() {
        let dir = TempDir::new("identity");
        let (a, b, copy) = (
            dir.path().join("a.mov"),
            dir.path().join("b.mov"),
            dir.path().join("copy of a.mov"),
        );
        let one = SampleClip {
            frames: 3,
            ..SampleClip::default()
        };
        let two = SampleClip {
            frames: 5,
            rgb: [0.9, 0.2, 0.1],
            ..one
        };
        write_clip(&a, &one);
        write_clip(&b, &two);
        std::fs::copy(&a, &copy).unwrap();

        let mut library = library();
        let mut p = Project::new();
        let mut footage = Footage::of(&p);
        let Arrival::New(id) = added(&mut library, &mut p, &mut footage, read(&a)) else {
            panic!("a new clip");
        };
        let known = identity(&p, id);
        // The same file again, and the same footage under another name.
        let again = added(&mut library, &mut p, &mut footage, read(&a));
        assert_eq!(again, Arrival::Known(id));
        let other = added(&mut library, &mut p, &mut footage, read(&copy));
        assert_eq!(other, Arrival::Copy { of: id, path: copy });
        assert!(matches!(
            added(&mut library, &mut p, &mut footage, read(&b)),
            Arrival::New(_)
        ));
        assert_eq!(p.media().len(), 2);

        // Opened again, with other footage at the clip's path.
        let mut p = Project::from_json(&p.to_json().unwrap()).unwrap();
        write_clip(&a, &two);
        let mut library = self::library();
        let mut footage = Footage::of(&p);
        let changed = added(&mut library, &mut p, &mut footage, read(&a));
        let Arrival::Changed(which, differences) = changed else {
            panic!("{changed:?}");
        };
        assert_eq!(which, id);
        assert!(!differences.is_empty());
        assert!(library.catalog.get(id).is_none(), "nothing plays from it");
        assert_eq!(identity(&p, id), known, "and it is not saved as the source");
        assert_eq!(
            p.media_ref(id).unwrap().duration,
            Some(one.rate.time_of_frame(3))
        );

        // Even when the catalog has it (the user looks at it), saving never takes it over.
        library.place(id, read(&a), SavedSource::default());
        sync_media_ref(&mut p, library.catalog.get(id).unwrap());
        assert_eq!(identity(&p, id), known);

        // The right file is back.
        write_clip(&a, &one);
        let back = read(&a);
        if back.original.identity() == Some(&known) {
            assert_eq!(
                added(&mut library, &mut p, &mut footage, back),
                Arrival::Known(id)
            );
        }
    }

    /// Reading the project's own sources adds nothing to it.
    #[test]
    fn a_source_that_left_the_project_does_not_come_back() {
        let dir = TempDir::new("gone");
        let a = dir.path().join("a.mov");
        write_clip(
            &a,
            &SampleClip {
                frames: 2,
                ..SampleClip::default()
            },
        );
        let (mut library, mut p) = (library(), Project::new());
        let mut footage = Footage::of(&p);
        let arrivals = library.add_clip(&mut p, &mut footage, read(&a), false);
        assert_eq!(arrivals, vec![]);
        assert!(p.media().is_empty() && library.catalog.is_empty());
    }

    /// Undoing a relink or a profile choice changes what is read, not only what is saved.
    #[test]
    fn an_undo_is_followed_by_the_catalog() {
        let dir = TempDir::new("undo");
        let (a, b) = (dir.path().join("a.mov"), dir.path().join("b.mov"));
        let one = SampleClip {
            frames: 3,
            ..SampleClip::default()
        };
        write_clip(&a, &one);
        std::fs::copy(&a, &b).unwrap();
        let (mut library, mut p) = (library(), Project::new());
        let mut footage = Footage::of(&p);
        let Arrival::New(id) = added(&mut library, &mut p, &mut footage, read(&a)) else {
            panic!("a new clip");
        };
        assert_eq!(
            library.reconcile(&mut p, &[id]),
            Reconciled::default(),
            "nothing to follow"
        );

        let profile = |p: &mut Project, choice| {
            let m = crate::profiles::with_profile(p.media_ref(id).unwrap(), choice);
            assert!(p.update_media("Choose input profile", vec![m]).unwrap());
        };
        profile(&mut p, Some("apple-log"));
        let done = library.reconcile(&mut p, &[id]);
        assert_eq!(done.changed, HashSet::from([id]));
        let chosen = |l: &Library| l.catalog.get(id).unwrap().overrides.input_profile.clone();
        assert_eq!(chosen(&library).as_deref(), Some("apple-log"));
        assert!(p.undo());
        library.reconcile(&mut p, &[id]);
        assert_eq!(chosen(&library), None);
        assert!(p.redo());
        library.reconcile(&mut p, &[id]);
        assert_eq!(chosen(&library).as_deref(), Some("apple-log"));

        // Relinked to b, then undone: a has to be read again.
        let clip = read(&b);
        let m = crate::relink::relinked(p.media_ref(id).unwrap(), &clip);
        assert!(p.update_media("Relink media", vec![m]).unwrap());
        let saved = SavedSource::from_metadata(&p.media_ref(id).unwrap().metadata);
        library.place(id, clip, saved);
        assert_eq!(library.reconcile(&mut p, &[id]), Reconciled::default());
        assert_eq!(chosen(&library).as_deref(), Some("apple-log"), "kept");
        assert!(p.undo());
        let done = library.reconcile(&mut p, &[id]);
        assert_eq!(done.reread, vec![id]);
        assert!(library.catalog.get(id).is_none());
        // And so has b when that is done again, although the file at a couldn't be used.
        assert!(p.redo());
        assert_eq!(library.reconcile(&mut p, &[id]).reread, vec![id]);

        // Taken out of the project, then put back.
        library.place(id, read(&b), SavedSource::default());
        assert!(p.remove_media("Remove from project", &[id]).unwrap());
        assert_eq!(library.reconcile(&mut p, &[id]).gone, vec![id]);
        assert!(library.catalog.is_empty());
        assert!(p.undo());
        assert_eq!(library.reconcile(&mut p, &[id]).reread, vec![id]);
    }

    /// The user accepts another file at a source's path, undoes that and does it again: the
    /// path never changes, only which content is the source's.
    #[test]
    fn accepting_another_file_can_be_undone_and_done_again() {
        let dir = TempDir::new("accept");
        let a = dir.path().join("a.mov");
        let one = SampleClip {
            frames: 3,
            ..SampleClip::default()
        };
        write_clip(&a, &one);
        let (mut library, mut p) = (library(), Project::new());
        let mut footage = Footage::of(&p);
        let Arrival::New(id) = added(&mut library, &mut p, &mut footage, read(&a)) else {
            panic!("a new clip");
        };
        write_clip(&a, &SampleClip { frames: 5, ..one });
        let read_a = |library: &mut Library, p: &mut Project| {
            let mut footage = Footage::of(p);
            library.add_clip(p, &mut footage, read(&a), false).remove(0)
        };
        assert!(matches!(read_a(&mut library, &mut p), Arrival::Changed(..)));
        let m = crate::relink::relinked(p.media_ref(id).unwrap(), &read(&a));
        assert!(p.update_media("Relink media", vec![m]).unwrap());
        assert_eq!(library.reconcile(&mut p, &[id]).reread, [id]);
        assert_eq!(read_a(&mut library, &mut p), Arrival::Known(id));
        assert!(p.undo());
        assert_eq!(library.reconcile(&mut p, &[id]).reread, [id]);
        assert!(matches!(read_a(&mut library, &mut p), Arrival::Changed(..)));
        assert!(p.redo());
        assert_eq!(library.reconcile(&mut p, &[id]).reread, [id], "read again");
        assert_eq!(read_a(&mut library, &mut p), Arrival::Known(id));
    }

    /// The stems of one mix are equally long and begin and end in silence, so their sizes and
    /// ends are the same. Each is a file of its own; only a missing one is recognized, by its
    /// name.
    #[test]
    fn stems_of_a_mix_are_not_copies_of_each_other() {
        let dir = TempDir::new("stems");
        let (drums, bass) = (dir.path().join("Drums.wav"), dir.path().join("Bass.wav"));
        let elsewhere = dir.path().join("Backup").join("Drums.wav");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        crate::testing::write_stem(&drums, 1);
        crate::testing::write_stem(&bass, 3);
        std::fs::copy(&drums, &elsewhere).unwrap();
        let (one, two) = (read(&drums), read(&bass));
        assert_eq!(
            one.original.identity(),
            two.original.identity(),
            "as far as the ends tell"
        );

        let (mut library, mut p) = (library(), Project::new());
        let mut footage = Footage::of(&p);
        let Arrival::New(id) = added(&mut library, &mut p, &mut footage, one) else {
            panic!("a new clip");
        };
        let other = added(&mut library, &mut p, &mut footage, two);
        assert!(matches!(other, Arrival::New(_)), "{other:?}");
        // Missing: the file of its name is offered, not added.
        library.forget(id);
        let back = added(&mut library, &mut p, &mut footage, read(&elsewhere));
        assert_eq!(
            back,
            Arrival::Copy {
                of: id,
                path: elsewhere
            }
        );
        assert_eq!(p.media().len(), 2);
    }

    /// Another project is opened: what the old one was still reading stops at once.
    #[test]
    fn a_closed_project_stops_its_imports() {
        let dir = TempDir::new("closing");
        write_clip(
            &dir.path().join("a.mov"),
            &SampleClip {
                frames: 2,
                ..SampleClip::default()
            },
        );
        let mut library = library();
        let job = library.import(vec![dir.path().to_path_buf()]);
        let control = library.jobs[&job].clone();
        library.clear();
        assert!(control.is_cancelled());
        assert!(!library.is_importing());
    }

    fn on_battery() -> PowerProfile {
        fc_power::decide(
            &fc_power::PowerObservation {
                source: fc_power::PowerSource::Battery,
                ..fc_power::PowerObservation::DESKTOP
            },
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        )
    }

    /// A folder import through the forwarding threads, on battery: every clip is reported
    /// with the current generation, every proxy is accounted for (checked from packet
    /// timestamps during the import, or left for later), and a thumbnail runs once its slot is
    /// on screen. After `clear`, the old import's events no longer count.
    #[test]
    fn folder_import_and_visible_thumbnails_on_battery() {
        use futures::StreamExt;

        let Some(dir) = footage() else {
            return;
        };
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut library = Library::new(crate::testing::registry(), &on_battery(), tx, None);
        let job = library.import(vec![dir.clone()]);

        let mut project = Project::new();
        let mut footage = Footage::default();
        let mut clips = Vec::new();
        let summary = crate::testing::block_on(async {
            loop {
                match rx.next().await.expect("import events") {
                    LibraryEvent::Import {
                        generation,
                        job: from,
                        event,
                    } => {
                        assert!(library.is_current(generation) && from == job);
                        match event {
                            ImportEvent::Clip { clip, .. } => {
                                match added(&mut library, &mut project, &mut footage, *clip) {
                                    Arrival::New(id) => clips.push(id),
                                    other => panic!("{other:?}"),
                                }
                            }
                            ImportEvent::Finished(s) => break s,
                            _ => {}
                        }
                    }
                    LibraryEvent::Thumbnail(_) => panic!("no thumbnail was asked for"),
                }
            }
        });
        assert!(clips.len() >= 3);
        assert_eq!(summary.clips, clips.len());
        assert_eq!(project.media().len(), clips.len());
        // The catalog checks proxies from packet timestamps in every profile when the
        // provider can; only those it cannot are left for when a clip is opened.
        assert!(summary.proxies > 0, "{summary:?}");
        assert_eq!(
            summary.verified + summary.not_usable + summary.deferred,
            summary.proxies,
            "{summary:?}"
        );
        for id in &clips {
            let entry = library.catalog.get(*id).unwrap();
            assert_eq!(project.media_ref(*id).unwrap().path, entry.path());
            assert!(dir.join(entry.file_name()).exists());
        }

        // Background thumbnails wait on battery; on screen, one renders.
        let first = clips[0];
        assert!(library.request_thumbnail(first));
        library.thumbnails().on_screen(first);
        let thumb = crate::testing::block_on(async {
            loop {
                if let LibraryEvent::Thumbnail(ThumbnailEvent::Ready {
                    ticket,
                    media,
                    thumbnail,
                    ..
                }) = rx.next().await.expect("thumbnail event")
                {
                    assert_eq!(media, first);
                    assert_eq!(library.head_frame_finished(ticket), None, "a poster");
                    assert!(
                        !library.thumbnail_finished(media, ticket + 1000),
                        "not its ticket"
                    );
                    assert!(library.thumbnail_finished(media, ticket));
                    break thumbnail;
                }
            }
        });
        assert!(thumb.width <= 320 && thumb.height <= 180 && thumb.width > 0);
        assert_eq!(thumb.rgba.len(), (thumb.width * thumb.height * 4) as usize);

        // A frame at a clip's in point has its own ticket and does not end the poster's.
        let key = (first, Time::from_secs_int(1));
        library.request_head_frame(key).unwrap();
        library.request_head_frame(key).unwrap(); // already on its way: no second request
        library.head_frames().on_screen(key);
        let head = crate::testing::block_on(async {
            loop {
                match rx.next().await.expect("thumbnail event") {
                    LibraryEvent::Thumbnail(ThumbnailEvent::Ready {
                        ticket,
                        media,
                        thumbnail,
                        ..
                    }) => {
                        assert_eq!(media, first);
                        assert_eq!(library.head_frame_finished(ticket), Some(key));
                        assert_eq!(library.head_frame_finished(ticket), None);
                        break thumbnail;
                    }
                    LibraryEvent::Thumbnail(ThumbnailEvent::Failed { error, .. }) => {
                        panic!("{error}")
                    }
                    _ => {}
                }
            }
        });
        assert!(head.width <= 256 && head.height <= 144 && head.width > 0);

        library.clear();
        assert!(!library.is_current(0));
        assert!(library.catalog.is_empty());
        assert!(
            !library.thumbnail_finished(first, 0) && library.head_frame_finished(0).is_none(),
            "nothing pending any more"
        );
    }

    /// Nothing is left for when the power is back: packet timestamps are enough to check a
    /// proxy, and reading them costs little.
    #[test]
    fn a_proxy_is_checked_by_its_import_on_battery() {
        use futures::StreamExt;

        let dir = TempDir::new("battery-proxy");
        std::fs::create_dir(dir.path().join("Proxy")).unwrap();
        let clip = SampleClip::default();
        write_clip(&dir.path().join("a.mov"), &clip);
        let small = SampleClip {
            width: 160,
            height: 90,
            ..clip
        };
        write_clip(&dir.path().join("Proxy").join("a.mov"), &small);
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut library = Library::new(crate::testing::registry(), &on_battery(), tx, None);
        library.import(vec![dir.path().to_path_buf()]);
        let summary = crate::testing::block_on(async {
            loop {
                if let LibraryEvent::Import {
                    event: ImportEvent::Finished(s),
                    ..
                } = rx.next().await.expect("import events")
                {
                    break s;
                }
            }
        });
        assert_eq!(
            (summary.proxies, summary.verified, summary.deferred),
            (1, 1, 0),
            "{summary:?}"
        );
    }

    /// A project saved before its media was read (or with a proxy that turned out not to be
    /// usable) learns its lengths when it is opened. That alone is nothing to save.
    #[test]
    fn what_a_file_says_about_itself_is_no_unsaved_change() {
        let dir = crate::testing::TempDir::new("sync-media");
        let path = dir.path().join("theme.wav");
        crate::testing::write_silence(&path, 2);
        let mut p = Project::new();
        let id = p.add_media(&path);
        p.media_mut(id).unwrap().proxy = Some("old/theme.wav".into());
        let mut p = Project::from_json(&p.to_json().unwrap()).unwrap();
        let mut c = Catalog::new();
        let clip = importer().import_clip(&path, None).unwrap();
        c.insert(id, clip).unwrap();
        assert!(!sync_media_ref(&mut p, c.get(id).unwrap()));
        let m = p.media_ref(id).unwrap();
        assert_eq!(m.duration, Some(Time::from_secs_int(2)));
        assert_eq!(m.proxy, None);
        // What the user chose is.
        c.overrides_mut(id).unwrap().disable_proxy = true;
        assert!(sync_media_ref(&mut p, c.get(id).unwrap()));
        assert!(!sync_media_ref(&mut p, c.get(id).unwrap()), "once");
        *c.overrides_mut(id).unwrap() = UserOverrides::default();
        assert!(sync_media_ref(&mut p, c.get(id).unwrap()), "taken back");
    }

    #[test]
    fn project_media_refs_follow_the_catalog_and_keep_overrides() {
        let Some(mut e) = entry("A001_06150834_C076.mov") else {
            return;
        };
        let mut p = Project::new();
        let id = p.add_media(e.path());
        e.id = id;
        assert!(!sync_media_ref(&mut p, &e), "only read from the file");
        let m = p.media_ref(id).unwrap();
        assert_eq!(m.duration, e.duration());
        assert_eq!(
            m.proxy.as_deref(),
            Some(e.proxy.as_ref().unwrap().path.as_path())
        );

        e.overrides.input_profile = Some("rec709".into());
        assert!(sync_media_ref(&mut p, &e), "the user chose a profile");
        let saved = Project::from_json(&p.to_json().unwrap()).unwrap();
        let restored = SavedSource::from_metadata(&saved.media_ref(id).unwrap().metadata);
        assert_eq!(restored.overrides, e.overrides);

        // Reopening: the clip lands under the project's id with its overrides.
        let dir = footage().unwrap();
        let name = "A001_06150834_C076.mov";
        let clip = importer()
            .import_clip(&dir.join(name), Some(&dir.join("Proxy").join(name)))
            .unwrap();
        let mut library = library();
        let mut reopened = saved.clone();
        let mut footage = Footage::of(&reopened);
        for _ in 0..2 {
            // The same file again refreshes the entry instead of adding one.
            let got = added(&mut library, &mut reopened, &mut footage, clip.clone());
            assert_eq!(got, Arrival::Known(id));
            assert_eq!(
                library.catalog.get(id).unwrap().input_profile(),
                Some("rec709")
            );
        }
        assert_eq!(reopened.media().len(), 1);
    }
}
