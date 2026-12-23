//! The catalog: every known source with a stable [`MediaId`], what was probed about it and,
//! kept apart, what the user overrode.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use fc_color::{ProfileRegistry, UnhandledTransfer};
use fc_core::{IdAllocator, MediaId, Time};
use fc_media::VideoStreamInfo;
use serde::{Deserialize, Serialize};

use crate::day::{CalendarDate, RecordingDay};
use crate::error::CatalogError;
use crate::file::SourceFile;
use crate::identity::SourceIdentity;
use crate::import::{ImportEvent, ImportedClip};
use crate::location::{Location, recording_location};
use crate::pairing::{PairingIssue, PairingStatus, ProxyPairing, TimeMapping};
use crate::relink::{Invalidation, LostSource};
use crate::suggest::{ProfileDiagnosis, ProfileSuggestion, SuggestionReason, diagnose_profile};
use crate::thumbnail::{ThumbnailSize, ThumbnailSpec};

/// Choices the user made about a source. Stored apart from probed data, so re-probing or
/// relinking never loses them, and saved with the project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserOverrides {
    /// Input profile id to use instead of the suggestion.
    pub input_profile: Option<String>,
    /// Recording day to file the clip under instead of the detected one.
    pub recording_day: Option<CalendarDate>,
    /// Never use the proxy, even when it is verified.
    pub disable_proxy: bool,
}

/// Which file of an entry a decoder should open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceRole {
    Original,
    Proxy,
}

/// The file to decode for preview and how its times relate to the original's.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreviewSource<'a> {
    pub role: SourceRole,
    pub file: &'a SourceFile,
    /// Original time to this file's time.
    pub mapping: TimeMapping,
}

/// Something the UI should point out about an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryWarning {
    /// Tagged PQ or HLG: shown unconverted until supported.
    UnhandledTransfer(UnhandledTransfer),
    /// No profile matched and none was chosen.
    NoInputProfile,
    /// A proxy exists but failed a check; the original is used instead.
    ProxyNotUsable(Vec<PairingIssue>),
}

/// One source known to the catalog: an original, its optional camera proxy and metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: MediaId,
    pub original: SourceFile,
    pub proxy: Option<ProxyPairing>,
    pub recorded: Option<RecordingDay>,
    /// The catalog's suggestion; see [`CatalogEntry::input_profile`] for the effective one.
    pub profile: ProfileSuggestion,
    pub overrides: UserOverrides,
}

impl CatalogEntry {
    fn new(id: MediaId, clip: ImportedClip) -> CatalogEntry {
        CatalogEntry {
            id,
            original: clip.original,
            proxy: clip.proxy,
            recorded: clip.recorded,
            profile: clip.profile,
            overrides: UserOverrides::default(),
        }
    }

    pub fn path(&self) -> &Path {
        self.original.path()
    }

    pub fn file_name(&self) -> String {
        self.original.file_name()
    }

    pub fn video(&self) -> Option<&VideoStreamInfo> {
        self.original.video().map(|(_, v)| v)
    }

    pub fn duration(&self) -> Option<Time> {
        self.original.duration()
    }

    /// The day to file the clip under: the user's choice, else the detected day.
    pub fn recording_date(&self) -> Option<CalendarDate> {
        self.overrides
            .recording_day
            .or(self.recorded.as_ref().map(|r| r.date))
    }

    /// Where the clip was recorded, when the camera wrote it into the file.
    pub fn location(&self) -> Option<Location> {
        recording_location(&self.original.description.tags)
    }

    /// The input profile to use: the user's choice, else the suggestion.
    pub fn input_profile(&self) -> Option<&str> {
        self.overrides
            .input_profile
            .as_deref()
            .or(self.profile.profile.as_deref())
    }

    /// How the source's colors will be converted and how sure that is: a known profile, an
    /// assumed one, or a source Framecut cannot convert. Show it instead of silently
    /// assuming; use [`ProfileDiagnosis::preview_profile`] for preview and
    /// [`ProfileDiagnosis::export_gate`] before an export.
    pub fn profile_diagnosis(&self, profiles: &ProfileRegistry) -> ProfileDiagnosis {
        diagnose_profile(
            &self.original.description,
            &self.profile,
            self.overrides.input_profile.as_deref(),
            profiles,
        )
    }

    /// The proxy, when it is verified and not disabled.
    pub fn usable_proxy(&self) -> Option<&ProxyPairing> {
        self.proxy
            .as_ref()
            .filter(|p| !self.overrides.disable_proxy && p.usable_for_preview() && p.file.is_some())
    }

    /// The verified proxy if there is one, else the original.
    pub fn preview_source(&self) -> PreviewSource<'_> {
        // `usable_proxy` checked that the proxy was probed; a pairing read from a damaged
        // project file without one falls back to the original instead of panicking.
        match self
            .usable_proxy()
            .and_then(|p| Some((p, p.file.as_ref()?)))
        {
            Some((p, file)) => PreviewSource {
                role: SourceRole::Proxy,
                file,
                mapping: p.mapping().unwrap_or(TimeMapping::IDENTITY),
            },
            None => PreviewSource {
                role: SourceRole::Original,
                file: &self.original,
                mapping: TimeMapping::IDENTITY,
            },
        }
    }

    /// The file to take thumbnails from: the proxy when its metadata matches (verified or
    /// still waiting for the timestamp check, which a still frame does not depend on), else
    /// the original. Saves decoding a full-size original for a small picture.
    pub fn thumbnail_source(&self) -> (SourceRole, &SourceFile) {
        let proxy = self
            .proxy
            .as_ref()
            .filter(|p| !self.overrides.disable_proxy && p.issues.is_empty());
        match proxy.and_then(|p| p.file.as_ref()) {
            Some(f) => (SourceRole::Proxy, f),
            None => (SourceRole::Original, &self.original),
        }
    }

    pub fn warnings(&self) -> Vec<EntryWarning> {
        let mut out = Vec::new();
        if let Some(t) = self.profile.unhandled_transfer {
            out.push(EntryWarning::UnhandledTransfer(t));
        }
        if self.video().is_some()
            && self.input_profile().is_none()
            && self.profile.reason != SuggestionReason::UnhandledTransfer
        {
            out.push(EntryWarning::NoInputProfile);
        }
        if let Some(p) = &self.proxy
            && let PairingStatus::NotUsable(issues) = p.status()
        {
            out.push(EntryWarning::ProxyNotUsable(issues.to_vec()));
        }
        out
    }

    /// What identifies the original wherever it is, when its content could be read.
    pub fn identity(&self) -> Option<&SourceIdentity> {
        self.original.identity()
    }

    /// What the project file should keep about this entry.
    pub fn saved(&self) -> SavedSource {
        SavedSource {
            overrides: self.overrides.clone(),
            identity: self.original.identity.clone(),
        }
    }
}

/// What a project file keeps about one source, in its media reference's metadata under
/// [`SavedSource::METADATA_KEY`]: the user's overrides and the source's identity. Both are
/// optional on disk, so projects written before either load, and a damaged field loses only
/// itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSource {
    #[serde(default)]
    pub overrides: UserOverrides,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<SourceIdentity>,
}

impl SavedSource {
    /// The key of the catalog's object in a media reference's metadata.
    pub const METADATA_KEY: &'static str = "framecut.catalog";

    /// Reads the catalog's part of a media reference's metadata. Missing or unreadable
    /// fields read as unset.
    pub fn from_metadata(metadata: &serde_json::Value) -> SavedSource {
        let Some(saved) = metadata.get(Self::METADATA_KEY) else {
            return SavedSource::default();
        };
        let field = |name: &str| saved.get(name).cloned();
        SavedSource {
            overrides: field("overrides")
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default(),
            identity: field("identity").and_then(|v| serde_json::from_value(v).ok()),
        }
    }

    /// Writes the catalog's part into a media reference's metadata, leaving other keys
    /// (and fields of the catalog's object this version does not know) alone, and removes
    /// it when there is nothing to keep. Returns whether `metadata` changed.
    ///
    /// An identity already saved is kept when this one has none: the source's content could
    /// not be read this time (a locked or offline file), and dropping the saved identity
    /// would let a different file at the path pass unnoticed later. A saved identity is
    /// replaced only by another identity.
    pub fn write_metadata(&self, metadata: &mut serde_json::Value) -> bool {
        let before = metadata.clone();
        let mut saved = match metadata.get(Self::METADATA_KEY) {
            Some(serde_json::Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        match serde_json::to_value(&self.overrides) {
            Ok(v) if self.overrides != UserOverrides::default() => {
                saved.insert("overrides".into(), v);
            }
            _ => {
                saved.remove("overrides");
            }
        }
        if let Some(id) = &self.identity
            && let Ok(v) = serde_json::to_value(id)
        {
            saved.insert("identity".into(), v);
        }
        match &mut *metadata {
            serde_json::Value::Object(map) if saved.is_empty() => {
                map.remove(Self::METADATA_KEY);
            }
            serde_json::Value::Object(map) => {
                map.insert(Self::METADATA_KEY.into(), saved.into());
            }
            _ if saved.is_empty() => {}
            other => {
                let mut map = serde_json::Map::new();
                map.insert(Self::METADATA_KEY.into(), saved.into());
                *other = map.into();
            }
        }
        *metadata != before
    }

    /// The lost-source description to search for, when this source is not at `path`.
    pub fn lost(&self, media: MediaId, path: &Path) -> LostSource {
        LostSource {
            media,
            path: path.to_path_buf(),
            identity: self.identity.clone(),
        }
    }
}

/// Entries recorded on one day, in recording order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayGroup {
    /// `None` collects entries with no known day.
    pub date: Option<CalendarDate>,
    pub entries: Vec<MediaId>,
}

/// Every source the project knows, by stable id.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    entries: BTreeMap<MediaId, CatalogEntry>,
    by_path: HashMap<PathBuf, MediaId>,
}

impl Catalog {
    pub fn new() -> Catalog {
        Catalog::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: MediaId) -> Option<&CatalogEntry> {
        self.entries.get(&id)
    }

    /// Entries in id order.
    pub fn entries(&self) -> impl Iterator<Item = &CatalogEntry> {
        self.entries.values()
    }

    pub fn find_by_path(&self, path: &Path) -> Option<MediaId> {
        self.by_path.get(path).copied()
    }

    /// Adds a clip with a new id from `ids`, or updates the entry already at that path
    /// (keeping its id and overrides).
    pub fn add(&mut self, clip: ImportedClip, ids: &mut IdAllocator) -> MediaId {
        if let Some(id) = self.find_by_path(clip.path()) {
            self.replace_probed(id, clip);
            return id;
        }
        let id = ids.media();
        self.by_path.insert(clip.path().to_path_buf(), id);
        self.entries.insert(id, CatalogEntry::new(id, clip));
        id
    }

    /// Adds a clip under an id the caller already has, for example from a saved project.
    pub fn insert(&mut self, id: MediaId, clip: ImportedClip) -> Result<(), CatalogError> {
        if self.entries.contains_key(&id) {
            return Err(CatalogError::DuplicateId(id));
        }
        // If the same file is already listed under another id, path lookups find the newest.
        self.by_path.insert(clip.path().to_path_buf(), id);
        self.entries.insert(id, CatalogEntry::new(id, clip));
        Ok(())
    }

    pub fn remove(&mut self, id: MediaId) -> Option<CatalogEntry> {
        let entry = self.entries.remove(&id)?;
        if self.by_path.get(entry.path()) == Some(&id) {
            self.by_path.remove(entry.path());
        }
        Some(entry)
    }

    fn replace_probed(&mut self, id: MediaId, clip: ImportedClip) {
        let Some(entry) = self.entries.get_mut(&id) else {
            return;
        };
        let old_path = entry.path().to_path_buf();
        entry.original = clip.original;
        entry.proxy = clip.proxy;
        entry.recorded = clip.recorded;
        entry.profile = clip.profile;
        if old_path != entry.path() {
            if self.by_path.get(&old_path) == Some(&id) {
                self.by_path.remove(&old_path);
            }
            self.by_path.insert(entry.path().to_path_buf(), id);
        }
    }

    /// Points an entry at a relinked (or re-probed) original. Keeps the id and the user's
    /// overrides, and returns what the caller must refresh for it. The caller is
    /// responsible for having asked before pointing a source at a file that is not
    /// identical to it (see [`crate::RelinkProposal`]).
    pub fn relink(
        &mut self,
        id: MediaId,
        clip: ImportedClip,
    ) -> Result<Invalidation, CatalogError> {
        let old = self
            .entries
            .get(&id)
            .ok_or(CatalogError::UnknownMedia(id))?;
        let invalidation = Invalidation::between(old, &clip);
        self.replace_probed(id, clip);
        Ok(invalidation)
    }

    /// The user's choices for an entry, to change them.
    pub fn overrides_mut(&mut self, id: MediaId) -> Option<&mut UserOverrides> {
        self.entries.get_mut(&id).map(|e| &mut e.overrides)
    }

    /// Records a timestamp verification. Returns the entry it applied to, if the original is
    /// still in the catalog with the same proxy, and neither file changed (was re-probed with
    /// another size or modified time) since the verification started.
    pub fn set_verified(&mut self, original: SourceFile, pairing: ProxyPairing) -> Option<MediaId> {
        let id = self.find_by_path(original.path())?;
        let entry = self.entries.get_mut(&id)?;
        let current = entry.proxy.as_ref()?;
        let stamp = |p: &ProxyPairing| p.file.as_ref().map(|f| f.stamp);
        if current.path != pairing.path
            || entry.original.stamp != original.stamp
            || stamp(current) != stamp(&pairing)
        {
            return None;
        }
        entry.original = original;
        entry.proxy = Some(pairing);
        Some(id)
    }

    /// Applies an import event: adds or updates clips and verifications. Returns the entry
    /// the event changed, if any.
    pub fn apply(&mut self, event: &ImportEvent, ids: &mut IdAllocator) -> Option<MediaId> {
        match event {
            ImportEvent::Clip { clip, .. } => Some(self.add((**clip).clone(), ids)),
            ImportEvent::Verified { original, pairing } => {
                self.set_verified((**original).clone(), (**pairing).clone())
            }
            _ => None,
        }
    }

    /// Entries whose proxy passed the metadata checks but whose timestamps have not been
    /// decoded yet.
    pub fn needs_verification(&self) -> Vec<MediaId> {
        self.entries()
            .filter(|e| {
                e.proxy
                    .as_ref()
                    .is_some_and(ProxyPairing::needs_verification)
            })
            .map(|e| e.id)
            .collect()
    }

    /// Entries whose original is no longer at its path.
    pub fn missing(&self) -> Vec<MediaId> {
        self.entries()
            .filter(|e| !e.path().exists())
            .map(|e| e.id)
            .collect()
    }

    /// Entries grouped by recording day, oldest first, with undated entries last. Within a
    /// day, entries are in recording order, then by file name.
    pub fn days(&self) -> Vec<DayGroup> {
        let mut groups: BTreeMap<(bool, Option<CalendarDate>), Vec<&CatalogEntry>> =
            BTreeMap::new();
        for e in self.entries() {
            let date = e.recording_date();
            groups.entry((date.is_none(), date)).or_default().push(e);
        }
        groups
            .into_iter()
            .map(|((_, date), mut entries)| {
                entries.sort_by_cached_key(|e| {
                    (
                        e.recorded
                            .as_ref()
                            .and_then(|r| r.seconds_of_day)
                            .unwrap_or(u32::MAX),
                        e.file_name(),
                        e.id,
                    )
                });
                DayGroup {
                    date,
                    entries: entries.iter().map(|e| e.id).collect(),
                }
            })
            .collect()
    }

    /// What to render for an entry's thumbnail: the frame shown at `at` (original time;
    /// `None` for the first frame), fitted into `size`.
    pub fn thumbnail_spec(
        &self,
        id: MediaId,
        profiles: &ProfileRegistry,
        at: Option<Time>,
        size: ThumbnailSize,
    ) -> Result<ThumbnailSpec, CatalogError> {
        let entry = self.get(id).ok_or(CatalogError::UnknownMedia(id))?;
        let (role, file) = entry.thumbnail_source();
        let (stream, video) = file
            .video()
            .ok_or_else(|| CatalogError::NoVideo(file.path().to_path_buf()))?;
        let profile = match entry.input_profile() {
            Some(pid) => Some(
                profiles
                    .get(pid)
                    .ok_or_else(|| fc_color::ProfileError::UnknownProfile(pid.to_string()))?
                    .clone(),
            ),
            None => None,
        };
        // Camera proxies share the original's clock (checked by pairing).
        Ok(ThumbnailSpec {
            media: id,
            role,
            path: file.path().to_path_buf(),
            stamp: file.stamp,
            stream: stream.index,
            rotation: video.rotation,
            sample_aspect_ratio: video.sample_aspect_ratio,
            tagged: video.color.clone(),
            profile,
            at,
            size,
        })
    }
}
