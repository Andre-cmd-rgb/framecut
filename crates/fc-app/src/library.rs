//! The media catalog behind the media browser.
//!
//! Folders and files are imported by `fc-catalog`'s [`Importer`]: each clip is reported the
//! moment it is probed, with its recording day, input profile and proxy pairing. Thumbnails
//! come from its [`Thumbnailer`]. Both report on their own threads; small forwarding threads
//! block on those channels and pass events to the UI's channel, so nothing polls.
//!
//! Thumbnails are requested at background priority and promoted to visible priority when
//! their slot is on screen (see [`ThumbnailQueue::on_screen`]). On battery only visible ones
//! run; plugged in, the rest follow.
//!
//! Catalog entries use the project's [`MediaId`]s: a new original is registered with
//! `Project::add_media` and the catalog entry takes the same id.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;

use fc_catalog::import::verification_preferences;
use fc_catalog::{
    Catalog, CatalogEntry, ImportEvent, ImportJob, ImportOptions, ImportedClip, Importer,
    PairingStatus, ProbeCache, ThumbnailEvent, ThumbnailPriority, ThumbnailSize, ThumbnailTicket,
    Thumbnailer, UserOverrides,
};
use fc_color::ProfileRegistry;
use fc_core::{MediaId, Time};
use fc_media::ProviderRegistry;
use fc_power::PowerProfile;
use fc_timeline::Project;
use futures::channel::mpsc::UnboundedSender;
use serde_json::Value;

use crate::media::{MediaItem, Thumbnail};

/// What the catalog's workers report, forwarded to the UI.
#[derive(Debug)]
pub enum LibraryEvent {
    Import {
        /// The catalog generation the import started in; events from before the last
        /// [`Library::clear`] belong to another project and are dropped.
        generation: u64,
        /// The folder or files the import started from, for messages.
        source: String,
        event: ImportEvent,
    },
    Thumbnail(ThumbnailEvent),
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
    /// Imports of the current project that have not reported `Finished`.
    imports: Cell<usize>,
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
            imports: Cell::new(0),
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

    /// Imports folders (with subfolders) and files in the background. Each folder is one job;
    /// loose files share one.
    pub fn import(&self, paths: &[PathBuf]) {
        let mut files = Vec::new();
        for p in paths {
            if p.is_dir() {
                let job = self
                    .importer
                    .import_folder(p, &self.power, ImportOptions::default());
                self.forward_job(display_name(p), job);
            } else if p.is_file() {
                files.push(p.clone());
            }
        }
        self.import_files(files);
    }

    /// Imports `files` in the background as one job. The caller knows they are files (a
    /// project being opened looked off the UI thread): none is looked at again here.
    pub fn import_files(&self, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let source = match files.as_slice() {
            [one] => display_name(one),
            many => format!("{} files", many.len()),
        };
        let job = self
            .importer
            .import_files(files, &self.power, ImportOptions::default());
        self.forward_job(source, job);
    }

    /// Whether an import of this project is still running (its proxies are being checked).
    pub fn is_importing(&self) -> bool {
        self.imports.get() > 0
    }

    /// An import of the current project reported `Finished`.
    pub fn import_finished(&self) {
        self.imports.set(self.imports.get().saturating_sub(1));
    }

    fn forward_job(&self, source: String, job: ImportJob) {
        self.imports.set(self.imports.get() + 1);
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
                        source: source.clone(),
                        event,
                    };
                    if tx.unbounded_send(e).is_err() {
                        break;
                    }
                }
            });
        if let Err(e) = spawned {
            log::error!("cannot follow the import: {e}");
            self.import_finished();
        }
    }

    /// Adds or refreshes a probed clip under the project's id for its file, registering new
    /// files with the project. Returns the id and whether the project gained a source.
    pub fn add_clip(&mut self, project: &mut Project, clip: ImportedClip) -> (MediaId, bool) {
        let path = clip.path().to_path_buf();
        if let Some(id) = self.catalog.find_by_path(&path) {
            let _ = self.catalog.relink(id, clip);
            return (id, false);
        }
        let existing = project
            .media()
            .iter()
            .find(|m| m.path == path && self.catalog.get(m.id()).is_none())
            .map(|m| (m.id(), saved_overrides(&m.metadata)));
        let (id, added) = match existing {
            Some((id, overrides)) => {
                let _ = self.catalog.insert(id, clip);
                if let (Some(o), Some(slot)) = (overrides, self.catalog.overrides_mut(id)) {
                    *slot = o;
                }
                (id, false)
            }
            None => {
                let id = project.add_media(&path);
                let _ = self.catalog.insert(id, clip);
                (id, true)
            }
        };
        (id, added)
    }

    /// Asks for `media`'s thumbnail unless one is already on its way.
    pub fn request_thumbnail(&self, media: MediaId) {
        if self.thumbnails.is_pending(media) {
            return;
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
            }
            Err(e) => log::warn!("no thumbnail for {media}: {e}"),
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
        let source = entry.file_name();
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
                    source,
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

    pub fn set_power_profile(&mut self, power: &PowerProfile) {
        self.power = *power;
        self.thumbnailer.set_power_profile(power);
    }

    /// Forgets every entry (another project was opened).
    pub fn clear(&mut self) {
        self.thumbnails.cancel_all();
        self.heads.cancel_all();
        self.thumbnailer.cancel_background();
        self.catalog = Catalog::new();
        self.verifying.clear();
        self.imports.set(0);
        self.generation.fetch_add(1, Ordering::AcqRel);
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

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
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

/// The browser's view of a catalog entry. The thumbnail is filled in when it arrives.
pub fn media_item(entry: &CatalogEntry) -> MediaItem {
    let path = entry.path().to_path_buf();
    MediaItem {
        id: entry.id,
        name: path
            .file_stem()
            .map_or_else(|| entry.file_name(), |s| s.to_string_lossy().into_owned()),
        path,
        duration: entry.duration(),
        day: entry
            .recording_date()
            .map_or_else(|| "Unknown".to_string(), |d| d.to_string()),
        proxy_status: proxy_status(entry),
        thumbnail: None,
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

pub fn thumbnail(t: &fc_catalog::Thumbnail) -> Thumbnail {
    Thumbnail {
        width: t.width,
        height: t.height,
        rgba: Arc::from(t.rgba.as_slice()),
    }
}

/// Where the catalog keeps its part of a project's media reference.
const METADATA_KEY: &str = "framecut.catalog";

fn saved_overrides(metadata: &Value) -> Option<UserOverrides> {
    serde_json::from_value(metadata.get(METADATA_KEY)?.get("overrides")?.clone()).ok()
}

/// Copies what the project should remember about a source from the catalog into its media
/// reference: length, the paired proxy and the user's overrides. Returns whether the
/// overrides changed (the project then has unsaved changes). The rest is read from the files
/// again whenever the project is opened: filling it in is no change of the user's, and must
/// not make a project ask to be saved that was only opened.
pub fn sync_media_ref(project: &mut Project, entry: &CatalogEntry) -> bool {
    let Some(m) = project.media_mut(entry.id) else {
        return false;
    };
    m.duration = entry.duration();
    m.proxy = entry
        .proxy
        .as_ref()
        .filter(|p| p.issues.is_empty())
        .map(|p| p.path.clone());
    let overrides = (entry.overrides != UserOverrides::default())
        .then(|| serde_json::to_value(&entry.overrides).ok())
        .flatten();
    let before = saved_overrides(&m.metadata);
    match (&mut m.metadata, overrides) {
        (Value::Object(map), None) => {
            map.remove(METADATA_KEY);
        }
        (Value::Object(map), Some(o)) => {
            map.insert(METADATA_KEY.into(), serde_json::json!({ "overrides": o }));
        }
        (other, Some(o)) => {
            *other = serde_json::json!({ METADATA_KEY: { "overrides": o } });
        }
        (_, None) => {}
    }
    before.unwrap_or_default() != entry.overrides
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{footage, importer};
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
        let item = media_item(&e);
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
        library.import(std::slice::from_ref(&dir));

        let mut project = Project::new();
        let mut clips = Vec::new();
        let summary = crate::testing::block_on(async {
            loop {
                match rx.next().await.expect("import events") {
                    LibraryEvent::Import {
                        generation, event, ..
                    } => {
                        assert!(library.is_current(generation));
                        match event {
                            ImportEvent::Clip { clip, .. } => {
                                clips.push(library.add_clip(&mut project, *clip).0)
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
        library.request_thumbnail(first);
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
        assert_eq!(
            thumbnail(&thumb).rgba.len(),
            (thumb.width * thumb.height * 4) as usize
        );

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
        assert!(sync_media_ref(&mut p, &e));
        let saved = Project::from_json(&p.to_json().unwrap()).unwrap();
        let restored = saved_overrides(&saved.media_ref(id).unwrap().metadata).unwrap();
        assert_eq!(restored, e.overrides);

        // Reopening: the clip lands under the project's id with its overrides.
        let dir = footage().unwrap();
        let name = "A001_06150834_C076.mov";
        let clip = importer()
            .import_clip(&dir.join(name), Some(&dir.join("Proxy").join(name)))
            .unwrap();
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let power = fc_power::decide(
            &fc_power::PowerObservation::DESKTOP,
            fc_power::UserOverride::Automatic,
            fc_power::MachineInfo::detect(),
        );
        let mut library = Library::new(crate::testing::registry(), &power, tx, None);
        let mut reopened = saved.clone();
        let (got, added) = library.add_clip(&mut reopened, clip.clone());
        assert_eq!((got, added), (id, false));
        assert_eq!(
            library.catalog.get(id).unwrap().input_profile(),
            Some("rec709")
        );
        // The same file again refreshes the entry instead of adding one.
        assert_eq!(library.add_clip(&mut reopened, clip), (id, false));
        assert_eq!(reopened.media().len(), 1);

        e.overrides = UserOverrides::default();
        assert!(sync_media_ref(&mut p, &e));
        assert!(saved_overrides(&p.media_ref(id).unwrap().metadata).is_none());
    }
}
