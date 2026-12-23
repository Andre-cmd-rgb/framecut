//! Importing: discover, probe (through the cache), pair proxies, date and profile each clip,
//! and report it at once; verify proxy timestamps afterwards as lower-priority work.
//!
//! [`Importer::import_folder`] returns an [`ImportJob`] whose channel delivers
//! [`ImportEvent`]s as work completes, so a UI can show each clip the moment it is probed.
//! The job does its work on a few short-lived threads and then stops; nothing polls.
//!
//! Power: probing a folder the user dropped runs with the profile's `background_threads`
//! workers. When a provider supports packet-timestamp scanning
//! ([`fc_media::MediaProvider::stream_times`]), proxy verification needs no decoding and runs
//! eagerly right after probing in every power profile so preview uses the verified camera proxy
//! immediately instead of falling back to software-decoding the original. So is reading where
//! the pictures of each original end, which its clips' length goes by. Providers without
//! `stream_times` fall back to decoding timestamps in a lower-priority lane only when the
//! profile allows offscreen work (`background.thumbnails_offscreen`, true when plugged in); on
//! battery they are left for [`Importer::verify_pairing`] when a clip is opened. Results
//! already in the cache are used in every profile, since they cost nothing.

use std::collections::HashSet;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fc_color::ProfileRegistry;
use fc_media::{DecodePreferences, MediaError, ProviderRegistry};
use fc_power::PowerProfile;

use crate::cache::{PROBE_CACHE_FORMAT, ProbeCache, ProbeKey, ProbeRecord, providers_key};
use crate::day::{RecordingDay, recording_day_from_maps};
use crate::discover::{self, DiscoveryHints, Found, Neighbors, WalkItem};
use crate::error::CatalogError;
use crate::file::{FileStamp, SourceFile, absolute, file_name_of};
use crate::identity::{SourceIdentity, read_slices};
use crate::pairing::{
    FrameSpan, PairingIssue, ProxyPairing, Side, check_timestamps, read_frame_span,
};
use crate::pool::{WorkPool, panic_message};
use crate::suggest::{ProfileSuggestion, suggest_profile};

/// Everything the catalog learned about one original, before it has a [`fc_core::MediaId`].
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedClip {
    pub original: SourceFile,
    pub proxy: Option<ProxyPairing>,
    pub recorded: Option<RecordingDay>,
    pub profile: ProfileSuggestion,
}

impl ImportedClip {
    pub fn path(&self) -> &Path {
        self.original.path()
    }
}

/// When to decode timestamps to verify proxies during an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyPolicy {
    /// When the power profile allows offscreen background work.
    #[default]
    FollowPower,
    /// Always, for example when the user asked to check a card.
    Always,
    /// Never during import; call [`Importer::verify_pairing`] when a clip is opened.
    OnDemand,
}

#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Descend into subfolders.
    pub recursive: bool,
    pub verify: VerifyPolicy,
    pub discovery: DiscoveryHints,
    /// Read every original's identity slices again (128 KiB each) even when the probe cache
    /// already knows the file, so each clip's [`SourceFile::identity`] describes the bytes on
    /// disk now. The cache recognizes a file by path, size and modified time; a different
    /// file with the same three would otherwise be reported with the old identity. Files named
    /// one by one are also read as named: one in a proxy folder is not taken for the original
    /// next to that folder. Set it when reopening a project, whose clips are then checked
    /// against their saved identities; a plain folder import does not need it.
    pub recheck_content: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        ImportOptions {
            recursive: true,
            verify: VerifyPolicy::default(),
            discovery: DiscoveryHints::default(),
            recheck_content: false,
        }
    }
}

/// How much of a file's identity to establish while probing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Identify {
    /// None (proxies).
    No,
    /// Take an identity when the cache has none.
    #[default]
    IfMissing,
    /// Read the slices again even when the cache has an identity; a cached record whose
    /// identity no longer matches the bytes is probed again.
    Fresh,
}

/// Steps of [`Importer::import_clip_counted`] beyond probing.
#[derive(Debug, Clone, Copy, Default)]
struct ClipSteps {
    /// The paths are absolute already.
    already_absolute: bool,
    /// Check proxy timestamps from packet times now, when a provider can.
    eager_packet_verify: bool,
    /// Stage cache records in their folder's bundle instead of writing them one by one.
    bundled_cache: bool,
    identify: Identify,
}

/// Why a file was not imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// A proxy whose original is not in the folder.
    OrphanProxy,
    /// Probed, but holds neither audio nor video.
    NotMedia,
}

/// What went wrong with a file that could not be imported, for telling the user in plain
/// words what to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailureKind {
    /// No file at that path (any more).
    NotFound,
    /// The system would not let the file or folder be read: permissions, a lock, a disk that
    /// went away.
    Unreadable,
    /// Not a format any provider reads.
    Unsupported,
    /// A provider recognized the format but could not read the file: damaged or incomplete.
    Damaged,
    /// It doesn't say when its pictures are shown ([`CatalogError::NoLength`]).
    NoLength,
    /// Its name, or a folder's, is not valid Unicode: a project could not be saved with it.
    Name,
    /// A bug in Framecut or a provider.
    Internal,
}

impl FailureKind {
    pub fn of(error: &CatalogError) -> FailureKind {
        match error {
            CatalogError::Media(e) => match e {
                MediaError::NotFound(_) => FailureKind::NotFound,
                MediaError::Io { .. } => FailureKind::Unreadable,
                MediaError::Unsupported(_) => FailureKind::Unsupported,
                MediaError::Damaged { .. }
                | MediaError::PathUnavailable { .. }
                | MediaError::NoSuchStream { .. }
                | MediaError::Provider { .. }
                | MediaError::Cancelled => FailureKind::Damaged,
            },
            CatalogError::Io { .. } => FailureKind::Unreadable,
            CatalogError::NoLength(_) => FailureKind::NoLength,
            CatalogError::NotUnicode(_) => FailureKind::Name,
            CatalogError::NotMedia(_)
            | CatalogError::NoVideo(_)
            | CatalogError::PixelLayout(_)
            | CatalogError::Profile(_) => FailureKind::Unsupported,
            CatalogError::UnknownMedia(_)
            | CatalogError::DuplicateId(_)
            | CatalogError::Cancelled
            | CatalogError::Internal(_) => FailureKind::Internal,
        }
    }
}

/// Progress of an import, in the order work completes.
#[derive(Debug)]
pub enum ImportEvent {
    /// An original was probed. `cached` is true when no file had to be probed.
    Clip {
        clip: Box<ImportedClip>,
        cached: bool,
    },
    /// The folder walk finished: `clips` originals were found in total.
    ScanFinished {
        clips: usize,
    },
    /// A proxy's timestamps were decoded and compared. Replaces the clip's original (now with
    /// its decoded span) and pairing.
    Verified {
        original: Box<SourceFile>,
        pairing: Box<ProxyPairing>,
    },
    Skipped {
        path: PathBuf,
        reason: SkipReason,
    },
    /// A file or folder could not be read or probed.
    Failed {
        path: PathBuf,
        kind: FailureKind,
        /// The error in the provider's or the system's words, for logs and details.
        error: String,
    },
    /// Always the last event.
    Finished(ImportSummary),
}

/// Totals for a finished import.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportSummary {
    pub clips: usize,
    /// Clips with a proxy file next to them.
    pub proxies: usize,
    /// Proxies whose decoded timestamps matched (usable for preview).
    pub verified: usize,
    /// Proxies with a failed check, never used for preview.
    pub not_usable: usize,
    /// Proxies whose timestamp check was left for later by the power profile.
    pub deferred: usize,
    /// Files a provider probed, including failed probes.
    pub probed: usize,
    /// Files whose probe came from the cache.
    pub cache_hits: usize,
    /// Timestamp spans measured (from packet timestamps when supported, else decoded).
    pub decoded_spans: usize,
    pub skipped: usize,
    pub ignored: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub elapsed: Duration,
}

/// Probes, pairs and verifies media through the providers and profiles it is given. Cheap to
/// clone; clones share nothing mutable.
#[derive(Clone)]
pub struct Importer {
    registry: ProviderRegistry,
    profiles: Arc<ProfileRegistry>,
    cache: ProbeCache,
    providers: String,
}

impl fmt::Debug for Importer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Importer")
            .field("providers", &self.providers)
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

/// Decoder settings for timestamp verification: one thread per job (the pool already runs
/// jobs side by side), hardware when the provider has a verified path for the stream, and
/// frames left where they were decoded, since only their timestamps are read.
pub fn verification_preferences(_power: &PowerProfile) -> DecodePreferences {
    DecodePreferences {
        max_threads: 1,
        ..Default::default()
    }
}

/// Whether timestamp verification may run during an import under `power`.
pub fn verify_during_import(policy: VerifyPolicy, power: &PowerProfile) -> bool {
    match policy {
        VerifyPolicy::FollowPower => power.background.thumbnails_offscreen,
        VerifyPolicy::Always => true,
        VerifyPolicy::OnDemand => false,
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct ProbeStats {
    probed: usize,
    cache_hits: usize,
}

impl Importer {
    pub fn new(
        registry: ProviderRegistry,
        profiles: Arc<ProfileRegistry>,
        cache: ProbeCache,
    ) -> Importer {
        let providers = providers_key(&registry);
        Importer {
            registry,
            profiles,
            cache,
            providers,
        }
    }

    pub fn registry(&self) -> &ProviderRegistry {
        &self.registry
    }

    pub fn profiles(&self) -> &Arc<ProfileRegistry> {
        &self.profiles
    }

    pub fn cache(&self) -> &ProbeCache {
        &self.cache
    }

    /// The providers-and-versions string used in cache keys.
    pub fn providers_key(&self) -> &str {
        &self.providers
    }

    fn key(&self, path: PathBuf, stamp: FileStamp) -> ProbeKey {
        ProbeKey {
            path,
            stamp,
            providers: self.providers.clone(),
        }
    }

    /// Probes one file through the cache. With `identify`, also records its
    /// [`SourceIdentity`] (originals need it to be checked and relinked; one already in the
    /// cache is reused). Returns whether the cache answered.
    pub fn probe_file(
        &self,
        path: &Path,
        identify: bool,
    ) -> Result<(SourceFile, bool), CatalogError> {
        let identify = if identify {
            Identify::IfMissing
        } else {
            Identify::No
        };
        let mut stats = ProbeStats::default();
        let file = self.probe_file_counted(path, identify, &mut stats)?;
        Ok((file, stats.probed == 0))
    }

    /// Probes and identifies one file, reading its identity slices again even when the cache
    /// has them, so the identity describes the bytes on disk now.
    pub(crate) fn probe_fresh(&self, path: &Path) -> Result<SourceFile, CatalogError> {
        self.probe_file_counted(path, Identify::Fresh, &mut ProbeStats::default())
    }

    fn make_record(&self, file: &SourceFile) -> ProbeRecord {
        ProbeRecord {
            format: PROBE_CACHE_FORMAT,
            key: self.key(file.path().to_path_buf(), file.stamp),
            description: file.description.clone(),
            identity: file.identity.clone(),
            frame_span: file.frame_span,
        }
    }

    fn store_source_file(&self, file: &SourceFile, bundled: bool) {
        if self.cache.dir().is_none() {
            return;
        }
        let record = self.make_record(file);
        if bundled {
            self.cache.stage_in_bundle(record);
        } else {
            let _ = self.cache.store(&record);
        }
    }

    /// Probes one file through the cache without flushing a new/updated record to disk yet.
    /// Returns `(file, dirty)` where `dirty` indicates the record should be written to cache.
    /// When `already_absolute` is true, `path` is used as-is without re-running `absolute()`.
    /// With `bundled`, a record found in a file of its own (an older cache, or a single
    /// store) is marked dirty so it moves into its folder's bundle.
    fn probe_file_staged(
        &self,
        path: &Path,
        known_stamp: Option<FileStamp>,
        already_absolute: bool,
        identify: Identify,
        bundled: bool,
        stats: &mut ProbeStats,
    ) -> Result<(SourceFile, bool), CatalogError> {
        let path = if already_absolute {
            path.to_path_buf()
        } else {
            absolute(path)
        };
        let stamp = match known_stamp {
            Some(s) => s,
            None => FileStamp::read(&path).map_err(|e| CatalogError::io(&path, e))?,
        };
        let key = self.key(path, stamp);
        let mut slices = (identify == Identify::Fresh).then(|| read_slices(&key.path));
        if let Some((mut record, in_bundle)) = self.cache.load_located(&key) {
            // A record is keyed by path, size and modified time. Bytes that no longer match
            // its identity belong to another file with the same size and time: probe again.
            // So does a record without an identity (written before identities) when the
            // bytes must be described as they are now: nothing proves its probe is of these
            // bytes, and an identity built from it would pair new slices with an old probe.
            let stale = match (&slices, &record.identity) {
                (Some(Ok(now)), Some(id)) => !id.same_slices(now),
                (Some(Ok(_)), None) => identify == Identify::Fresh,
                _ => false,
            };
            if !stale {
                stats.cache_hits += 1;
                if matches!(slices, Some(Err(_))) {
                    // The content could not be read now: report no identity (unverified)
                    // rather than the cached one, and leave the record as it is.
                    let mut file = record.source_file();
                    file.identity = None;
                    return Ok((file, false));
                }
                let mut dirty = bundled && !in_bundle;
                if identify != Identify::No && record.identity.is_none() {
                    let now = slices.take().unwrap_or_else(|| read_slices(&key.path));
                    record.identity = now
                        .ok()
                        .map(|s| SourceIdentity::new(&record.description, s));
                    dirty |= record.identity.is_some();
                }
                return Ok((record.source_file(), dirty));
            }
        }
        stats.probed += 1;
        let description = self.registry.probe(&key.path)?;
        let identity = match identify {
            Identify::No => None,
            Identify::IfMissing | Identify::Fresh => slices
                .unwrap_or_else(|| read_slices(&key.path))
                .ok()
                .map(|s| SourceIdentity::new(&description, s)),
        };
        let record = ProbeRecord {
            format: PROBE_CACHE_FORMAT,
            key,
            description,
            identity,
            frame_span: None,
        };
        Ok((record.source_file(), true))
    }

    fn probe_file_counted(
        &self,
        path: &Path,
        identify: Identify,
        stats: &mut ProbeStats,
    ) -> Result<SourceFile, CatalogError> {
        let (file, dirty) = self.probe_file_staged(path, None, false, identify, false, stats)?;
        if dirty {
            self.store_source_file(&file, false);
        }
        Ok(file)
    }

    /// Reads `file.frame_span` from packet timestamps (no decoding) when not already set.
    /// Returns `Ok(true)` if freshly read, `Ok(false)` if already known, or
    /// `Err(MediaError::Unsupported(_))` when no provider supports packet-time scanning.
    fn try_packet_frame_span(&self, file: &mut SourceFile) -> Result<bool, MediaError> {
        if file.frame_span.is_some() {
            return Ok(false);
        }
        let stream = file.main_stream().ok_or_else(|| {
            MediaError::Unsupported(format!("{} has no video or audio", file.path().display()))
        })?;
        let times = self.registry.stream_times(file.path(), stream.index)?;
        file.measured(times);
        Ok(true)
    }

    /// Builds the catalog data for one original and its proxy (if any), synchronously. Runs the
    /// metadata pairing checks; timestamps are checked only if both spans are cached.
    pub fn import_clip(
        &self,
        original: &Path,
        proxy: Option<&Path>,
    ) -> Result<ImportedClip, CatalogError> {
        self.import_clip_counted(
            original,
            None,
            proxy,
            None,
            ClipSteps::default(),
            &mut ProbeStats::default(),
            &mut 0,
        )
    }

    /// Imports a relink candidate the user accepted: the file at `path` with the camera
    /// proxy next to it, if any. Its identity is read from the bytes on disk now, and the
    /// proxy's timestamps are checked from packet times when the provider can (no decoding);
    /// otherwise the pairing still needs [`Importer::verify_pairing`]. Give the result to
    /// [`crate::Catalog::relink`].
    pub fn relink_clip(&self, path: &Path) -> Result<ImportedClip, CatalogError> {
        let path = absolute(path);
        let proxy = Neighbors::new(&DiscoveryHints::default()).proxy_for(&path);
        self.import_clip_counted(
            &path,
            None,
            proxy.as_deref(),
            None,
            ClipSteps {
                already_absolute: true,
                eager_packet_verify: true,
                identify: Identify::Fresh,
                ..ClipSteps::default()
            },
            &mut ProbeStats::default(),
            &mut 0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn import_clip_counted(
        &self,
        original: &Path,
        original_stamp: Option<FileStamp>,
        proxy: Option<&Path>,
        proxy_stamp: Option<FileStamp>,
        steps: ClipSteps,
        stats: &mut ProbeStats,
        spans_measured: &mut usize,
    ) -> Result<ImportedClip, CatalogError> {
        let ClipSteps {
            already_absolute,
            eager_packet_verify,
            bundled_cache,
            identify,
        } = steps;
        if original.to_str().is_none() {
            return Err(CatalogError::NotUnicode(original.to_path_buf()));
        }
        let (mut file, mut orig_dirty) = self.probe_file_staged(
            original,
            original_stamp,
            already_absolute,
            identify,
            bundled_cache,
            stats,
        )?;
        if file.description.video().is_none() && file.description.audio().is_none() {
            if orig_dirty {
                self.store_source_file(&file, bundled_cache);
            }
            return Err(CatalogError::NotMedia(file.path().to_path_buf()));
        }
        // How long clips may be depends on where the pictures or the sound end, which what the
        // file declares doesn't tell (`SourceFile::duration`): read it from packet times (no
        // decoding) when a provider can. Of a file that was cut off, only what is left counts,
        // which is known.
        let mut nothing_there = None;
        while file.main_stream().is_some_and(|s| s.cut_off.is_none()) {
            match self.try_packet_frame_span(&mut file) {
                Ok(fresh) => {
                    orig_dirty |= fresh;
                    *spans_measured += usize::from(fresh);
                }
                Err(MediaError::Unsupported(_)) => {}
                // Recorders set up a track for pictures and then get none: the sound is good.
                Err(e @ MediaError::Damaged { .. }) if file.leave_out_empty() => {
                    orig_dirty = true;
                    nothing_there = Some(e);
                    continue;
                }
                // Nothing of it is there, whatever its header promises.
                Err(
                    e @ (MediaError::Damaged { .. }
                    | MediaError::Io { .. }
                    | MediaError::NotFound(_)),
                ) => return Err(e.into()),
                // A photo has no times to be missing.
                Err(e) if file.duration().is_none() && !file.description.photo => {
                    return Err(match file.video() {
                        Some(_) => CatalogError::NoLength(file.path().to_path_buf()),
                        None => e.into(),
                    });
                }
                // What can be read of a damaged file is worth having.
                Err(_) => {}
            }
            break;
        }
        if let Some(e) = nothing_there
            && file.stops_early()
        {
            return Err(e.into());
        }
        let mut proxy_dirty = false;
        let mut proxy = match proxy {
            Some(p) if file.description.video().is_some() => Some(
                match self.probe_file_staged(
                    p,
                    proxy_stamp,
                    already_absolute,
                    Identify::No,
                    bundled_cache,
                    stats,
                ) {
                    Ok((pf, dirty)) => {
                        proxy_dirty = dirty;
                        ProxyPairing::new(&file, pf.path().to_path_buf(), pf)
                    }
                    Err(e) => ProxyPairing::unreadable(
                        if already_absolute {
                            p.to_path_buf()
                        } else {
                            absolute(p)
                        },
                        e.to_string(),
                    ),
                },
            ),
            _ => None,
        };
        if eager_packet_verify
            && let Some(pairing) = proxy.as_mut()
            && pairing.needs_verification()
            && let Some(pf) = pairing.file.as_mut()
        {
            // Check the proxy first (cheaper); if no provider supports packet-time scanning,
            // leave the pairing unverified so the decode fallback follows the power profile.
            match self.try_packet_frame_span(pf) {
                Ok(fresh_p) => {
                    if fresh_p {
                        proxy_dirty = true;
                        *spans_measured += 1;
                    }
                    match self.try_packet_frame_span(&mut file) {
                        Ok(fresh_o) => {
                            if fresh_o {
                                orig_dirty = true;
                                *spans_measured += 1;
                            }
                            if let (Some(a), Some(b)) = (file.frame_span, pf.frame_span) {
                                pairing.issues = check_timestamps(a, b);
                                pairing.timestamps_verified = pairing.issues.is_empty();
                            }
                        }
                        Err(MediaError::Unsupported(_)) => {}
                        Err(e) => pairing.issues.push(PairingIssue::Unreadable {
                            side: Side::Original,
                            message: e.to_string(),
                        }),
                    }
                }
                Err(MediaError::Unsupported(_)) => {}
                Err(e) => pairing.issues.push(PairingIssue::Unreadable {
                    side: Side::Proxy,
                    message: e.to_string(),
                }),
            }
        }
        if orig_dirty {
            self.store_source_file(&file, bundled_cache);
        }
        if proxy_dirty && let Some(pf) = proxy.as_ref().and_then(|p| p.file.as_ref()) {
            self.store_source_file(pf, bundled_cache);
        }
        let desc = &file.description;
        let video_tags = desc.video().map(|(s, _)| &s.tags);
        let name = file_name_of(file.path());
        let recorded =
            recording_day_from_maps(&desc.tags, video_tags, Some(&name), file.stamp.modified);
        let profile = suggest_profile(desc, &self.profiles);
        Ok(ImportedClip {
            original: file,
            proxy,
            recorded,
            profile,
        })
    }

    /// The first and last presentation times of a file, from the cache, from packet timestamps
    /// when a provider supports them, or by decoding as a fallback (and then caching). Returns
    /// whether it had to measure the span.
    pub fn frame_span(
        &self,
        file: &mut SourceFile,
        prefs: &DecodePreferences,
    ) -> Result<(FrameSpan, bool), MediaError> {
        self.frame_span_inner(file, prefs, false)
    }

    fn frame_span_inner(
        &self,
        file: &mut SourceFile,
        prefs: &DecodePreferences,
        bundled_cache: bool,
    ) -> Result<(FrameSpan, bool), MediaError> {
        if let Some(span) = file.frame_span {
            return Ok((span, false));
        }
        let (stream, _) = file.video().ok_or_else(|| {
            MediaError::Unsupported(format!("{} has no video", file.path().display()))
        })?;
        // Without a known duration, seek far past any end rather than to the start (which
        // would report a frame near the beginning as the last one).
        let end = stream
            .duration
            .or(file.description.duration)
            .map(|d| stream.start.unwrap_or_default().max(fc_core::Time::ZERO) + d);
        let times = read_frame_span(&self.registry, file.path(), stream.index, end, prefs)?;
        file.measured(times);
        self.store_source_file(file, bundled_cache);
        Ok((times.into(), true))
    }

    /// Stage 2 of pairing: decodes (or reads from the cache) the first and last timestamps of
    /// both files and compares them. Returns the original with its span and the updated
    /// pairing. Does nothing for a pairing that already failed or is verified.
    pub fn verify_pairing(
        &self,
        original: &SourceFile,
        pairing: &ProxyPairing,
        prefs: &DecodePreferences,
    ) -> (SourceFile, ProxyPairing) {
        self.verify_counted(original, pairing, prefs, false).0
    }

    fn verify_counted(
        &self,
        original: &SourceFile,
        pairing: &ProxyPairing,
        prefs: &DecodePreferences,
        bundled_cache: bool,
    ) -> ((SourceFile, ProxyPairing), usize) {
        let mut original = original.clone();
        let mut pairing = pairing.clone();
        let mut decoded = 0;
        if !pairing.needs_verification() {
            return ((original, pairing), decoded);
        }
        let Some(proxy) = pairing.file.as_mut() else {
            return ((original, pairing), decoded);
        };
        // The proxy first: it is the cheap one, and if it cannot be read the expensive
        // original need not be decoded at all.
        let b = match self.frame_span_inner(proxy, prefs, bundled_cache) {
            Ok((span, fresh)) => {
                decoded += usize::from(fresh);
                span
            }
            Err(e) => {
                pairing.issues.push(PairingIssue::Unreadable {
                    side: Side::Proxy,
                    message: e.to_string(),
                });
                return ((original, pairing), decoded);
            }
        };
        match self.frame_span_inner(&mut original, prefs, bundled_cache) {
            Ok((a, fresh)) => {
                decoded += usize::from(fresh);
                pairing.issues = check_timestamps(a, b);
                pairing.timestamps_verified = pairing.issues.is_empty();
            }
            Err(e) => pairing.issues.push(PairingIssue::Unreadable {
                side: Side::Original,
                message: e.to_string(),
            }),
        }
        ((original, pairing), decoded)
    }

    /// Imports a folder, and its subfolders when `options.recursive`.
    pub fn import_folder(
        &self,
        folder: &Path,
        power: &PowerProfile,
        options: ImportOptions,
    ) -> ImportJob {
        let folder = folder.to_path_buf();
        self.scan_job(power, options, move |shared, pool| {
            shared.walk(pool, &absolute(&folder), &mut HashSet::new())
        })
    }

    /// Imports individual files, each with the proxy next to it if there is one. A file
    /// listed twice is imported once, and a camera proxy picked from its `Proxy/` folder
    /// imports its original (paired with it) instead, when the original is there. Looking
    /// around the files happens on the job's scan thread, never on the caller's.
    pub fn import_files(
        &self,
        files: Vec<PathBuf>,
        power: &PowerProfile,
        options: ImportOptions,
    ) -> ImportJob {
        self.scan_job(power, options, move |shared, pool| {
            shared.files(pool, &files, &mut HashSet::new())
        })
    }

    /// Imports files and folders together, as a drop delivers them: folders as
    /// [`Importer::import_folder`] does, files as [`Importer::import_files`] does, in one job.
    /// An original reached twice (a folder and a file inside it) is imported once. Telling
    /// files from folders happens on the scan thread too.
    pub fn import_paths(
        &self,
        paths: Vec<PathBuf>,
        power: &PowerProfile,
        options: ImportOptions,
    ) -> ImportJob {
        self.scan_job(power, options, move |shared, pool| {
            let mut seen = HashSet::new();
            let (folders, files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| p.is_dir());
            let mut clips = shared.files(pool, &files, &mut seen);
            for folder in folders {
                clips += shared.walk(pool, &absolute(&folder), &mut seen);
            }
            clips
        })
    }

    /// Starts a job whose sources `scan` finds on a thread of its own, returning how many it
    /// queued.
    fn scan_job(
        &self,
        power: &PowerProfile,
        options: ImportOptions,
        scan: impl FnOnce(&Shared, &WorkPool<ImportTask>) -> usize + Send + 'static,
    ) -> ImportJob {
        let job = ImportJob::start(self.clone(), power, options);
        let shared = Arc::clone(&job.control.shared);
        let pool = job.control.pool.clone();
        shared.outstanding.fetch_add(1, Ordering::AcqRel);
        let run = move || {
            let clips = match catch_unwind(AssertUnwindSafe(|| scan(&shared, &pool))) {
                Ok(clips) => clips,
                Err(panic) => {
                    shared.fail(
                        PathBuf::new(),
                        &CatalogError::Internal(panic_message(panic.as_ref())),
                    );
                    0
                }
            };
            shared.send(ImportEvent::ScanFinished { clips });
            shared.task_done();
        };
        if let Err(e) = std::thread::Builder::new()
            .name("fc-catalog-scan".into())
            .spawn(run)
        {
            // Without a scan thread nothing will run; finish with the error.
            let shared = &job.control.shared;
            shared.fail(
                PathBuf::new(),
                &CatalogError::Internal(format!("could not start the import: {e}")),
            );
            shared.task_done();
        }
        job
    }
}

enum ImportTask {
    Probe(Found),
    Verify {
        original: Box<SourceFile>,
        pairing: Box<ProxyPairing>,
    },
}

const PROBE_LANE: usize = 0;
const VERIFY_LANE: usize = 1;

struct Shared {
    importer: Importer,
    options: ImportOptions,
    events: Mutex<Option<Sender<ImportEvent>>>,
    cancelled: AtomicBool,
    /// Scan plus queued and running tasks. The task that brings it to zero sends `Finished`.
    outstanding: AtomicUsize,
    summary: Mutex<ImportSummary>,
    verify: Mutex<(bool, DecodePreferences)>,
    started: Instant,
}

impl Shared {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Queues the originals below `folder` that are not in `seen` yet; returns how many.
    fn walk(
        &self,
        pool: &WorkPool<ImportTask>,
        folder: &Path,
        seen: &mut HashSet<PathBuf>,
    ) -> usize {
        let mut clips = 0;
        let options = &self.options;
        discover::walk(
            folder,
            &options.discovery,
            options.recursive,
            &self.cancelled,
            &mut |item| match item {
                WalkItem::Clip(found) => {
                    if seen.insert(found.original.clone()) {
                        clips += 1;
                        self.enqueue(pool, ImportTask::Probe(found));
                    }
                }
                WalkItem::OrphanProxy(path) => {
                    self.summary().skipped += 1;
                    self.send(ImportEvent::Skipped {
                        path,
                        reason: SkipReason::OrphanProxy,
                    });
                }
                WalkItem::Ignored => self.summary().ignored += 1,
                WalkItem::Unreadable(path, error) => {
                    self.fail(path.clone(), &CatalogError::io(path, error));
                }
            },
        );
        clips
    }

    /// Queues single files that are not in `seen` yet, each with the proxy next to it;
    /// returns how many.
    fn files(
        &self,
        pool: &WorkPool<ImportTask>,
        files: &[PathBuf],
        seen: &mut HashSet<PathBuf>,
    ) -> usize {
        let mut near = Neighbors::new(&self.options.discovery);
        let mut clips = 0;
        for file in files {
            if self.is_cancelled() {
                break;
            }
            let file = absolute(file);
            // A project's own source is what it is, even when it lies in a proxy folder and an
            // original has appeared next to that since.
            let original = match self.options.recheck_content {
                true => file,
                false => near.original_for_proxy(&file).unwrap_or(file),
            };
            if !seen.insert(original.clone()) {
                continue;
            }
            clips += 1;
            let proxy = near.proxy_for(&original);
            self.enqueue(
                pool,
                ImportTask::Probe(Found {
                    original,
                    original_stamp: None,
                    proxy,
                    proxy_stamp: None,
                }),
            );
        }
        clips
    }

    fn fail(&self, path: PathBuf, error: &CatalogError) {
        self.summary().failed += 1;
        self.send(ImportEvent::Failed {
            path,
            kind: FailureKind::of(error),
            error: error.to_string(),
        });
    }

    fn summary(&self) -> std::sync::MutexGuard<'_, ImportSummary> {
        self.summary.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, event: ImportEvent) {
        let events = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = events.as_ref() {
            // A dropped receiver means nobody is listening; the work still completes.
            let _ = tx.send(event);
        }
    }

    fn enqueue(&self, pool: &WorkPool<ImportTask>, task: ImportTask) {
        self.outstanding.fetch_add(1, Ordering::AcqRel);
        let lane = match task {
            ImportTask::Probe(_) => PROBE_LANE,
            ImportTask::Verify { .. } => VERIFY_LANE,
        };
        pool.push(lane, task, false);
    }

    fn task_done(&self) {
        if self.outstanding.fetch_sub(1, Ordering::AcqRel) == 1 {
            let cache = self.importer.cache();
            cache.flush_bundles();
            cache.release_clean_bundles();
            let summary = {
                let mut s = self.summary();
                s.cancelled = self.is_cancelled();
                s.elapsed = self.started.elapsed();
                s.clone()
            };
            self.send(ImportEvent::Finished(summary));
            // Close the channel so receivers see the end.
            self.events.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }

    fn run(&self, pool: &WorkPool<ImportTask>, task: ImportTask) {
        if !self.is_cancelled() {
            let path = match &task {
                ImportTask::Probe(found) => found.original.clone(),
                ImportTask::Verify { original, .. } => original.path().to_path_buf(),
            };
            // A provider that panics on a damaged file must not leave the job without its
            // `Finished` event: report the file as failed and carry on.
            let outcome = catch_unwind(AssertUnwindSafe(|| match task {
                ImportTask::Probe(found) => self.probe(pool, found),
                ImportTask::Verify { original, pairing } => self.verify(&original, &pairing),
            }));
            if let Err(panic) = outcome {
                self.fail(path, &CatalogError::Internal(panic_message(panic.as_ref())));
            }
        }
        self.task_done();
    }

    fn probe(&self, pool: &WorkPool<ImportTask>, found: Found) {
        let mut stats = ProbeStats::default();
        let mut spans_measured = 0usize;
        let eager_packet_verify = self.options.verify != VerifyPolicy::OnDemand;
        let result = self.importer.import_clip_counted(
            &found.original,
            found.original_stamp,
            found.proxy.as_deref(),
            found.proxy_stamp,
            ClipSteps {
                already_absolute: true,
                eager_packet_verify,
                bundled_cache: true,
                identify: if self.options.recheck_content {
                    Identify::Fresh
                } else {
                    Identify::IfMissing
                },
            },
            &mut stats,
            &mut spans_measured,
        );
        {
            let mut s = self.summary();
            s.probed += stats.probed;
            s.cache_hits += stats.cache_hits;
            s.decoded_spans += spans_measured;
            if flush_due(s.probed - stats.probed, s.probed) {
                drop(s);
                self.importer.cache().flush_bundles();
            }
        }
        match result {
            Ok(clip) => {
                let needs_verify = clip
                    .proxy
                    .as_ref()
                    .is_some_and(ProxyPairing::needs_verification);
                let allowed = self.verify.lock().unwrap_or_else(|e| e.into_inner()).0;
                {
                    let mut s = self.summary();
                    s.clips += 1;
                    if let Some(p) = &clip.proxy {
                        s.proxies += 1;
                        if p.usable_for_preview() {
                            s.verified += 1;
                        } else if !p.issues.is_empty() {
                            s.not_usable += 1;
                        } else if !allowed {
                            s.deferred += 1;
                        }
                    }
                }
                let verify = needs_verify && allowed;
                let task = verify.then(|| ImportTask::Verify {
                    original: Box::new(clip.original.clone()),
                    pairing: Box::new(clip.proxy.clone().expect("checked above")),
                });
                self.send(ImportEvent::Clip {
                    clip: Box::new(clip),
                    cached: stats.probed == 0,
                });
                if let Some(task) = task {
                    self.enqueue(pool, task);
                }
            }
            Err(CatalogError::NotMedia(path)) => {
                self.summary().skipped += 1;
                self.send(ImportEvent::Skipped {
                    path,
                    reason: SkipReason::NotMedia,
                });
            }
            Err(e) => self.fail(found.original, &e),
        }
    }

    fn verify(&self, original: &SourceFile, pairing: &ProxyPairing) {
        let prefs = self
            .verify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .clone();
        let ((original, pairing), decoded) = self
            .importer
            .verify_counted(original, pairing, &prefs, true);
        {
            let mut s = self.summary();
            s.decoded_spans += decoded;
            if pairing.usable_for_preview() {
                s.verified += 1;
            } else {
                s.not_usable += 1;
            }
        }
        self.send(ImportEvent::Verified {
            original: Box::new(original),
            pairing: Box::new(pairing),
        });
    }
}

/// Steers a running import from anywhere: the thread reading its events holds the
/// [`ImportJob`], the UI holds this. Cloning shares the job; dropping one does nothing.
#[derive(Clone)]
pub struct ImportControl {
    shared: Arc<Shared>,
    pool: WorkPool<ImportTask>,
}

impl fmt::Debug for ImportControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportControl")
            .field(
                "outstanding",
                &self.shared.outstanding.load(Ordering::Relaxed),
            )
            .field("cancelled", &self.shared.cancelled.load(Ordering::Relaxed))
            .field("pool", &self.pool)
            .finish()
    }
}

/// A running import. Dropping it cancels whatever has not started yet.
#[derive(Debug)]
pub struct ImportJob {
    control: ImportControl,
    events: Receiver<ImportEvent>,
}

impl ImportControl {
    /// How many files are read at once from now on, at least one: the user asked for the
    /// import, so it always gets on. Files being read already finish.
    pub fn set_workers(&self, workers: u16) {
        let workers = usize::from(workers).max(1);
        self.pool.set_limits(workers, &[workers; 2]);
    }

    /// Whether timestamps are checked during the import, by a new power profile. Switching to
    /// a profile without offscreen work drops queued checks; they become on-demand.
    pub fn set_power_profile(&self, power: &PowerProfile) {
        let verify = verify_during_import(self.shared.options.verify, power);
        *self.shared.verify.lock().unwrap_or_else(|e| e.into_inner()) =
            (verify, verification_preferences(power));
        if !verify {
            let dropped = self
                .pool
                .take_where(|t| matches!(t, ImportTask::Verify { .. }));
            self.shared.summary().deferred += dropped.len();
            for _ in dropped {
                self.shared.task_done();
            }
        }
    }

    /// Stops starting new work. Jobs already running finish and may still report. A
    /// `Finished` event with `cancelled: true` follows.
    pub fn cancel(&self) {
        if self.shared.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        for _ in self.pool.take_where(|_| true) {
            self.shared.task_done();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.is_cancelled()
    }
}

impl ImportJob {
    fn start(importer: Importer, power: &PowerProfile, options: ImportOptions) -> ImportJob {
        let (tx, rx) = channel();
        let verify = verify_during_import(options.verify, power);
        let shared = Arc::new(Shared {
            importer,
            options,
            events: Mutex::new(Some(tx)),
            cancelled: AtomicBool::new(false),
            outstanding: AtomicUsize::new(0),
            summary: Mutex::new(ImportSummary::default()),
            verify: Mutex::new((verify, verification_preferences(power))),
            started: Instant::now(),
        });
        let worker_shared = Arc::clone(&shared);
        let pool = WorkPool::new("import", 2, move |task, pool| worker_shared.run(pool, task));
        let control = ImportControl { shared, pool };
        control.set_workers(power.background_threads);
        ImportJob {
            control,
            events: rx,
        }
    }

    /// A handle to cancel or re-budget the job from another thread.
    pub fn control(&self) -> ImportControl {
        self.control.clone()
    }

    /// Events in completion order; the last one is [`ImportEvent::Finished`], after which the
    /// channel closes.
    pub fn events(&self) -> &Receiver<ImportEvent> {
        &self.events
    }

    /// See [`ImportControl::set_power_profile`].
    pub fn set_power_profile(&self, power: &PowerProfile) {
        self.control.set_power_profile(power);
    }

    /// See [`ImportControl::cancel`].
    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// Blocks until the import finishes and returns every event, `Finished` last.
    pub fn wait(self) -> Vec<ImportEvent> {
        self.events.iter().collect()
    }
}

impl Drop for ImportJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Whether the probe cache is written now that an import has probed `after` files, `before` of
/// them earlier: after 256, and then each time there are twice as many. A folder's results are
/// one file, and writing it every so many clips took longer with each one.
fn flush_due(before: usize, after: usize) -> bool {
    let doubled = |n: usize| (n / 256).checked_ilog2();
    doubled(after) > doubled(before)
}

#[cfg(test)]
mod tests {
    use super::flush_due;

    /// Two at a time, as an original and its proxy are.
    #[test]
    fn a_folder_twice_as_large_is_written_once_more() {
        let times = |n: usize| (0..n / 2).filter(|i| flush_due(2 * i, 2 * i + 2)).count();
        assert_eq!([100, 256, 511, 1000, 20_000].map(times), [0, 1, 1, 2, 7]);
        assert!(!flush_due(300, 300), "nothing new");
    }
}
