//! The saved data: project, media references, sequences, tracks, clips and operations.
//!
//! Every struct keeps fields it does not know (from a newer minor format version) in an
//! `extra` map, so they survive a load and save.

use std::collections::HashSet;
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fc_core::{ClipId, FrameRate, IdAllocator, MediaId, Rational, Time, TrackId};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::file::DroppedTransition;
use crate::generator::{ClipSource, Generator, is_no_media, no_media};
use crate::history::History;
use crate::identity::ProjectId;
use crate::levels::{Gain, Opacity};
use crate::operations::Operations;
use crate::transition::{Transition, TransitionId};
use crate::{EditError, NewClip, math};

/// Version of the saved project format.
///
/// A file with a newer major version is refused. A newer minor version loads, and the fields
/// this build does not know are written back unchanged.
///
/// - 1.0: media, sequences, tracks, clips, operations.
/// - 1.1: transitions on tracks, generator clips (`generator`, no `media`), and the
///   `video.opacity` and `audio.gain` clip operations. 1.0 files load unchanged.
/// - 1.2: track names (an optional `name` on tracks, left out when the track has none). 1.0
///   and 1.1 files load unchanged; a 1.1 build keeps a name as an unknown field.
/// - 1.3: the project's identity (`project_id`, a UUID; see [`ProjectId`]). Older files load
///   with an identity derived from their contents; a 1.2 build keeps it as an unknown field.
/// - 1.4: whether the user chose a sequence's frame rate (an optional `frame_rate_chosen`; see
///   [`Sequence::frame_rate_chosen`]). Older files load without an answer; a 1.3 build keeps it
///   as an unknown field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FormatVersion {
    pub major: u32,
    pub minor: u32,
}

impl FormatVersion {
    /// The version this build writes.
    pub const CURRENT: FormatVersion = FormatVersion { major: 1, minor: 4 };
}

impl fmt::Display for FormatVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// A Framecut project: media references and sequences, plus this session's undo history
/// (which is not saved).
///
/// Read projects with [`Project::load`] or [`Project::from_json`]: they check versions and
/// invariants, which deserializing a `Project` directly skips.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub(crate) format_version: FormatVersion,
    #[serde(
        rename = "project_id",
        default = "no_id",
        deserialize_with = "crate::identity::lenient"
    )]
    pub(crate) id: ProjectId,
    #[serde(default)]
    pub(crate) ids: IdAllocator,
    #[serde(default)]
    pub(crate) media: Vec<MediaRef>,
    #[serde(default)]
    pub(crate) sequences: Vec<Sequence>,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
    #[serde(skip)]
    pub(crate) history: History,
    /// What loading removed; not saved.
    #[serde(skip)]
    pub(crate) dropped: Vec<DroppedTransition>,
    /// Counts changes in this session; not saved.
    #[serde(skip)]
    pub(crate) revision: u64,
}

fn no_id() -> ProjectId {
    ProjectId::NIL
}

impl Default for Project {
    fn default() -> Self {
        Project::new()
    }
}

impl Project {
    pub fn new() -> Project {
        Project {
            format_version: FormatVersion::CURRENT,
            id: ProjectId::new(),
            ids: IdAllocator::new(),
            media: Vec::new(),
            sequences: Vec::new(),
            extra: Map::new(),
            history: History::default(),
            dropped: Vec::new(),
            revision: 0,
        }
    }

    /// The format version that [`Project::save`] writes: the current one, or the newer minor
    /// version the project was loaded from.
    pub fn format_version(&self) -> FormatVersion {
        self.format_version
    }

    /// Which project this is ([`ProjectId`]): saved in the file, the same across saves, new
    /// for a project made with [`Project::new`].
    pub fn id(&self) -> ProjectId {
        self.id
    }

    /// Gives the project another identity, as Save As does: saving a copy under a new name
    /// with a new identity makes it a project of its own. Not a change to the project:
    /// [`Project::revision`] stays.
    pub fn set_id(&mut self, id: ProjectId) {
        self.id = id;
    }

    /// Counts changes to what the project saves, in this session: every applied edit that
    /// changed something, undo, redo, [`Project::add_media`], [`Project::add_sequence`] and
    /// [`Project::media_mut`] (which counts even if the caller then changes nothing). Cheap to
    /// read. A project read from a file starts at 0; clones keep the count.
    ///
    /// Note it when a save copies the project; if it still matches when the save finishes,
    /// the file holds what the user sees, and edits made while it was written otherwise.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Registers a source file and returns its stable ID. Not an undo step.
    pub fn add_media(&mut self, path: impl Into<PathBuf>) -> MediaId {
        self.revision += 1;
        let id = self.ids.media();
        self.media.push(MediaRef {
            id,
            path: path.into(),
            proxy: None,
            duration: None,
            metadata: Value::Null,
            extra: Map::new(),
        });
        id
    }

    pub fn media(&self) -> &[MediaRef] {
        &self.media
    }

    pub fn media_ref(&self, id: MediaId) -> Option<&MediaRef> {
        self.media.iter().find(|m| m.id == id)
    }

    /// For the catalog to fill in the proxy, duration and metadata. Not an undo step; counts
    /// as a change ([`Project::revision`]).
    pub fn media_mut(&mut self, id: MediaId) -> Option<&mut MediaRef> {
        let media = self.media.iter_mut().find(|m| m.id == id)?;
        self.revision += 1;
        Some(media)
    }

    /// Adds an empty sequence (48 kHz audio) and returns its index. Not an undo step.
    ///
    /// # Panics
    ///
    /// If [`Project::try_add_sequence`] refuses `frame_rate`. Every rate FFmpeg reports is
    /// accepted; use `try_add_sequence` for a rate a person typed or a script gave.
    #[track_caller]
    pub fn add_sequence(&mut self, name: impl Into<String>, frame_rate: FrameRate) -> usize {
        match self.try_add_sequence(name, frame_rate) {
            Ok(index) => index,
            Err(e) => panic!("{e}"),
        }
    }

    /// Adds an empty sequence (48 kHz audio) and returns its index. Not an undo step.
    ///
    /// A frame rate whose numerator or denominator (in lowest terms) is above `i32::MAX` is
    /// refused with [`EditError::InvalidFrameRate`]: a project holding it could not be opened
    /// again. Every rate FFmpeg reports fits.
    pub fn try_add_sequence(
        &mut self,
        name: impl Into<String>,
        frame_rate: FrameRate,
    ) -> Result<usize, EditError> {
        crate::validate::check_frame_rate(frame_rate)?;
        self.revision += 1;
        self.sequences.push(Sequence {
            name: name.into(),
            frame_rate,
            frame_rate_chosen: Some(false),
            audio_sample_rate: DEFAULT_SAMPLE_RATE,
            tracks: Vec::new(),
            extra: Map::new(),
        });
        Ok(self.sequences.len() - 1)
    }

    pub fn sequences(&self) -> &[Sequence] {
        &self.sequences
    }

    pub fn sequence(&self, index: usize) -> Option<&Sequence> {
        self.sequences.get(index)
    }

    /// Checks invariants after loading, clears link groups with a single member (as every
    /// edit does), drops transitions that no longer fit their clips (listed in
    /// [`Project::dropped_transitions`]) and makes sure new IDs never collide with saved ones.
    pub(crate) fn validate_loaded(&mut self) -> Result<(), EditError> {
        for seq in &mut self.sequences {
            seq.normalize_links();
            seq.sort_transitions();
        }
        let mut max = 0;
        let mut seen_media = HashSet::new();
        for m in &mut self.media {
            if !seen_media.insert(m.id) {
                return Err(EditError::DuplicateId(m.id.to_string()));
            }
            // A duration is the catalog's (set through `media_mut`, so no edit checks it): one
            // beyond MAX_TIME, from a damaged movie say, is read as unknown rather than make
            // the project impossible to open. The catalog measures it again.
            if m.duration
                .is_some_and(|d| crate::validate::check_range(d).is_err())
            {
                m.duration = None;
            }
            max = max.max(m.id.0);
        }
        let (mut seen_tracks, mut seen_clips) = (HashSet::new(), HashSet::new());
        let mut seen_transitions = HashSet::new();
        for seq in &self.sequences {
            for track in &seq.tracks {
                if !seen_tracks.insert(track.id) {
                    return Err(EditError::DuplicateId(track.id.to_string()));
                }
                max = max.max(track.id.0);
                for clip in &track.clips {
                    if !seen_clips.insert(clip.id) {
                        return Err(EditError::DuplicateId(clip.id.to_string()));
                    }
                    max = max.max(clip.id.0).max(clip.link.map_or(0, |g| g.0));
                }
                for transition in &track.transitions {
                    if !seen_transitions.insert(transition.id) {
                        return Err(EditError::DuplicateId(transition.id.to_string()));
                    }
                    max = max.max(transition.id.0);
                }
            }
        }
        let mut dropped = Vec::new();
        for (index, seq) in self.sequences.iter_mut().enumerate() {
            for track in &mut seq.tracks {
                let stale = crate::validate::stale_transitions(track);
                if stale.is_empty() {
                    continue;
                }
                // Both are in cut order, so one pass takes the stale ones out.
                let mut stale = stale.into_iter().peekable();
                let track = Arc::make_mut(track);
                for transition in std::mem::take(&mut track.transitions) {
                    match stale.next_if(|(id, _)| *id == transition.id) {
                        Some((_, reason)) => dropped.push(DroppedTransition {
                            sequence: index,
                            track: track.id,
                            transition,
                            reason,
                        }),
                        None => track.transitions.push(transition),
                    }
                }
            }
            crate::validate::check_sequence(None, seq, |id| seen_media.contains(id))?;
        }
        self.dropped = dropped;
        self.ids.observe(max);
        // Leave room for at least 2^52 new IDs, so no edit can exhaust the allocator.
        let highest = max.max(self.ids.next_id() - 1);
        if highest > IdAllocator::MAX / 2 {
            return Err(EditError::IdOutOfRange(highest));
        }
        Ok(())
    }
}

const DEFAULT_SAMPLE_RATE: u32 = 48_000;

fn default_sample_rate() -> u32 {
    DEFAULT_SAMPLE_RATE
}

/// A source file known to the project. Originals are never modified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaRef {
    pub(crate) id: MediaId,
    /// The original file. JSON holds only Unicode: any other part of a path is saved as
    /// U+FFFD, so the file is missing when the project is opened again and can be relinked,
    /// rather than the whole project being impossible to save.
    #[serde(serialize_with = "path_text")]
    pub path: PathBuf,
    /// A proxy paired with the original by the media catalog.
    #[serde(default, serialize_with = "proxy_text")]
    pub proxy: Option<PathBuf>,
    /// Length from the first presentation time, when known. Edits keep the source ranges
    /// they create or extend inside it.
    #[serde(default)]
    pub duration: Option<Time>,
    /// Catalog-owned description (streams, codecs, color). Opaque to the timeline.
    #[serde(default)]
    pub metadata: Value,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

fn path_text<S: Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&path.to_string_lossy())
}

fn proxy_text<S: Serializer>(proxy: &Option<PathBuf>, s: S) -> Result<S::Ok, S::Error> {
    proxy.as_deref().map(Path::to_string_lossy).serialize(s)
}

impl MediaRef {
    pub fn id(&self) -> MediaId {
        self.id
    }
}

/// A timeline: a frame rate, an audio rate and ordered tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sequence {
    pub(crate) name: String,
    pub(crate) frame_rate: FrameRate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) frame_rate_chosen: Option<bool>,
    #[serde(default = "default_sample_rate")]
    pub(crate) audio_sample_rate: u32,
    /// Shared copy-on-write, so undo steps and snapshots only copy the tracks an edit changes.
    #[serde(default, with = "arc_tracks")]
    pub(crate) tracks: Vec<Arc<Track>>,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

impl Sequence {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn frame_rate(&self) -> FrameRate {
        self.frame_rate
    }

    /// Whether the user chose the frame rate ([`crate::Edit::ChooseFrameRate`]), so that the
    /// first shot doesn't change it. `None` in files saved before format 1.4, which don't say.
    pub fn frame_rate_chosen(&self) -> Option<bool> {
        self.frame_rate_chosen
    }

    pub fn audio_sample_rate(&self) -> u32 {
        self.audio_sample_rate
    }

    /// All tracks. Within a kind, earlier tracks come first: V1 is the bottom video layer and
    /// A1 the first audio track.
    pub fn tracks(&self) -> impl Iterator<Item = &Track> {
        self.tracks.iter().map(|t| &**t)
    }

    /// Tracks of one kind, V1 (or A1) first.
    pub fn tracks_of(&self, kind: TrackKind) -> impl Iterator<Item = &Track> {
        self.tracks().filter(move |t| t.kind == kind)
    }

    pub fn track(&self, id: TrackId) -> Option<&Track> {
        self.tracks().find(|t| t.id == id)
    }

    pub fn clip(&self, id: ClipId) -> Option<&Clip> {
        self.tracks().flat_map(|t| &t.clips).find(|c| c.id == id)
    }

    /// The track holding clip `id`.
    pub fn track_of(&self, id: ClipId) -> Option<&Track> {
        self.tracks().find(|t| t.clips.iter().any(|c| c.id == id))
    }

    /// The clips `ids` with their tracks, in that order, without those that don't exist. One
    /// pass over the timeline however many there are: for more than a few, looking each up with
    /// [`Sequence::clip`] would read the whole timeline for every one.
    pub fn clips_of(&self, ids: &[ClipId]) -> Vec<(&Track, &Clip)> {
        let mut wanted: Vec<(ClipId, Option<(&Track, &Clip)>)> =
            ids.iter().map(|id| (*id, None)).collect();
        wanted.sort_unstable_by_key(|(id, _)| *id);
        wanted.dedup_by_key(|(id, _)| *id);
        let mut left = wanted.len();
        for track in self.tracks() {
            for clip in &track.clips {
                if left == 0 {
                    break;
                }
                if let Ok(i) = wanted.binary_search_by_key(&clip.id, |(id, _)| *id) {
                    wanted[i].1 = Some((track, clip));
                    left -= 1;
                }
            }
        }
        let found = |id: &ClipId| {
            let i = wanted.binary_search_by_key(id, |(id, _)| *id).ok()?;
            wanted[i].1
        };
        ids.iter().filter_map(found).collect()
    }

    pub fn transition(&self, id: TransitionId) -> Option<&Transition> {
        self.tracks()
            .flat_map(|t| &t.transitions)
            .find(|tr| tr.id == id)
    }

    /// The timeline range transition `id` covers.
    pub fn transition_span(&self, id: TransitionId) -> Option<Range<Time>> {
        self.tracks().find_map(|track| {
            let tr = track.transitions.iter().find(|tr| tr.id == id)?;
            track.transition_span(tr)
        })
    }

    /// Clip `id` and every clip linked to it, in track order. Empty if `id` does not exist.
    pub fn linked(&self, id: ClipId) -> Vec<ClipId> {
        match self.clip(id).map(|c| c.link) {
            None => Vec::new(),
            Some(None) => vec![id],
            Some(Some(group)) => self
                .tracks()
                .flat_map(|t| &t.clips)
                .filter(|c| c.link == Some(group))
                .map(|c| c.id)
                .collect(),
        }
    }
}

/// Serializes `Vec<Arc<Track>>` as a plain list of tracks.
mod arc_tracks {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::Track;

    pub(super) fn serialize<S: Serializer>(tracks: &[Arc<Track>], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(tracks.iter().map(|t| &**t))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<Arc<Track>>, D::Error> {
        Ok(Vec::<Track>::deserialize(d)?
            .into_iter()
            .map(Arc::new)
            .collect())
    }
}

/// Whether a track holds pictures or sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackKind {
    Video,
    Audio,
}

impl fmt::Display for TrackKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TrackKind::Video => "video",
            TrackKind::Audio => "audio",
        })
    }
}

/// Track switches.
///
/// `muted` silences an audio track and hides a video track. If any track of a kind is soloed,
/// only soloed tracks of that kind play. A locked track's clips cannot be edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrackFlags {
    pub muted: bool,
    pub solo: bool,
    pub locked: bool,
}

/// A track: clips of one kind, sorted by start and never overlapping, and the transitions
/// between them, sorted by cut.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub(crate) id: TrackId,
    pub(crate) kind: TrackKind,
    /// The user's name for the track; never empty (an empty saved name reads as none).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "non_empty_name"
    )]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) muted: bool,
    #[serde(default)]
    pub(crate) solo: bool,
    #[serde(default)]
    pub(crate) locked: bool,
    #[serde(default)]
    pub(crate) clips: Vec<Clip>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) transitions: Vec<Transition>,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

impl Track {
    pub(crate) fn new(id: TrackId, kind: TrackKind) -> Track {
        Track {
            id,
            kind,
            name: None,
            muted: false,
            solo: false,
            locked: false,
            clips: Vec::new(),
            transitions: Vec::new(),
            extra: Map::new(),
        }
    }

    /// Transitions between this track's clips, in timeline order. Their spans never overlap.
    pub fn transitions(&self) -> &[Transition] {
        &self.transitions
    }

    /// The transition at the out point of clip `id`.
    pub fn transition_from(&self, id: ClipId) -> Option<&Transition> {
        self.transitions.iter().find(|tr| tr.from == id)
    }

    /// The transition at the in point of clip `id`.
    pub fn transition_to(&self, id: ClipId) -> Option<&Transition> {
        self.transitions.iter().find(|tr| tr.to == id)
    }

    /// Whether a transition is at the in point of clip `id`, and at its out point.
    pub fn joined(&self, id: ClipId) -> (bool, bool) {
        (
            self.transition_to(id).is_some(),
            self.transition_from(id).is_some(),
        )
    }

    /// The timeline range `transition` covers, if it belongs to this track.
    pub fn transition_span(&self, transition: &Transition) -> Option<Range<Time>> {
        let from = self.clips.iter().find(|c| c.id == transition.from)?;
        Some(transition.span(from.timeline_end()))
    }

    pub fn id(&self) -> TrackId {
        self.id
    }

    pub fn kind(&self) -> TrackKind {
        self.kind
    }

    /// The name the user gave the track ("Titles", "Music"), or `None` when it has none and
    /// the app shows its default label (V1, A2). Never empty. Set by
    /// [`crate::Edit::RenameTrack`].
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    pub fn flags(&self) -> TrackFlags {
        TrackFlags {
            muted: self.muted,
            solo: self.solo,
            locked: self.locked,
        }
    }

    /// Clips sorted by timeline start, never overlapping.
    pub fn clips(&self) -> &[Clip] {
        &self.clips
    }

    /// The clip covering timeline time `t` (start inclusive, end exclusive).
    pub fn clip_at(&self, t: Time) -> Option<&Clip> {
        let i = self.clips.partition_point(|c| c.timeline_start <= t);
        self.clips[..i].last().filter(|c| c.contains(t))
    }

    /// End of the last clip, or zero for an empty track.
    pub fn end(&self) -> Time {
        self.clips.last().map_or(Time::ZERO, Clip::timeline_end)
    }

    pub(crate) fn insert_sorted(&mut self, clip: Clip) {
        let i = self
            .clips
            .partition_point(|c| c.timeline_start < clip.timeline_start);
        self.clips.insert(i, clip);
    }

    /// Puts `clips`, which are in timeline order, among the others in one pass.
    pub(crate) fn insert_all_sorted(&mut self, clips: Vec<Clip>) {
        self.clips.extend(clips);
        // Two sorted runs, which the sort merges.
        self.clips.sort_by_key(|c| c.timeline_start);
    }
}

/// Reads a saved track name; an empty one is no name, as [`crate::Edit::RenameTrack`] makes it.
fn non_empty_name<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.filter(|name| !name.is_empty()))
}

/// Identifies clips that move and trim together, such as a shot's picture and its sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LinkGroup(pub u64);

/// A source range placed on a track.
///
/// The clip shows source times `source_in .. source_in + duration * speed` over timeline times
/// `timeline_start .. timeline_start + duration`. Fields are read-only in practice: clips are
/// changed only through edits.
///
/// A generator clip (a title, a solid color) has a `generator` and [`crate::NO_MEDIA`] as its
/// media; its source times are the generator's own clock and have no limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    pub id: ClipId,
    /// The source file, or [`crate::NO_MEDIA`] for a generator clip.
    #[serde(default = "no_media", skip_serializing_if = "is_no_media")]
    pub media: MediaId,
    pub timeline_start: Time,
    /// Length on the timeline.
    pub duration: Time,
    /// Source time shown at `timeline_start`.
    pub source_in: Time,
    /// Source seconds per timeline second: 1 is real time, 2/5 is 40% slow motion.
    #[serde(default = "one")]
    pub speed: Rational,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkGroup>,
    /// Effects and grades in order, including the clip's opacity ([`Opacity`]) and gain
    /// ([`Gain`]). Unknown kinds are kept unchanged.
    #[serde(default, skip_serializing_if = "no_operations")]
    pub operations: Operations,
    /// What a generator clip draws instead of decoding `media`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<Generator>,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

fn one() -> Rational {
    Rational::ONE
}

fn no_operations(operations: &Operations) -> bool {
    operations.is_empty()
}

impl Clip {
    pub(crate) fn new(
        id: ClipId,
        spec: &NewClip,
        generator: Option<&Generator>,
        at: Time,
        link: Option<LinkGroup>,
    ) -> Clip {
        Clip {
            id,
            media: spec.media,
            timeline_start: at,
            duration: spec.duration,
            source_in: spec.source_in,
            speed: spec.speed,
            link,
            operations: Operations::default(),
            generator: generator.cloned(),
            extra: Map::new(),
        }
    }

    /// Where the clip's picture or sound comes from.
    pub fn source(&self) -> ClipSource<'_> {
        match &self.generator {
            Some(g) => ClipSource::Generator(g),
            None => ClipSource::Media(self.media),
        }
    }

    pub fn is_generator(&self) -> bool {
        self.generator.is_some()
    }

    /// The clip's opacity and fades (video clips).
    pub fn opacity(&self) -> Opacity {
        Opacity::from_operations(&self.operations)
    }

    /// The clip's gain and fades (audio clips).
    pub fn gain(&self) -> Gain {
        Gain::from_operations(&self.operations)
    }

    /// First timeline time after the clip.
    pub fn timeline_end(&self) -> Time {
        self.timeline_start + self.duration
    }

    /// End of the source range: `source_in + duration * speed`.
    pub fn source_out(&self) -> Time {
        self.source_in + self.duration.scale(self.speed)
    }

    pub fn source_range(&self) -> Range<Time> {
        self.source_in..self.source_out()
    }

    pub fn contains(&self, t: Time) -> bool {
        self.timeline_start <= t && t < self.timeline_end()
    }

    /// The exact source time shown at timeline time `t`, or `None` outside the clip.
    pub fn source_time_at(&self, t: Time) -> Option<Time> {
        self.contains(t).then(|| self.map_to_source(t))
    }

    /// Source time for timeline time `t`, without a range check.
    pub(crate) fn map_to_source(&self, t: Time) -> Time {
        self.source_in + (t - self.timeline_start).scale(self.speed)
    }

    /// Equal in everything but where it is on the timeline. Destructures so a new field cannot
    /// be missed.
    pub fn eq_ignoring_start(&self, other: &Clip) -> bool {
        let Clip {
            id,
            media,
            timeline_start: _,
            duration,
            source_in,
            speed,
            link,
            operations,
            generator,
            extra,
        } = self;
        *id == other.id
            && *media == other.media
            && *duration == other.duration
            && *source_in == other.source_in
            && *speed == other.speed
            && *link == other.link
            && *operations == other.operations
            && *generator == other.generator
            && *extra == other.extra
    }

    /// Equal in everything but the link group. Destructures so a new field cannot be missed.
    pub(crate) fn eq_ignoring_link(&self, other: &Clip) -> bool {
        let Clip {
            id,
            media,
            timeline_start,
            duration,
            source_in,
            speed,
            link: _,
            operations,
            generator,
            extra,
        } = self;
        *id == other.id
            && *media == other.media
            && *timeline_start == other.timeline_start
            && *duration == other.duration
            && *source_in == other.source_in
            && *speed == other.speed
            && *operations == other.operations
            && *generator == other.generator
            && *extra == other.extra
    }

    pub(crate) fn try_end(&self) -> Result<Time, EditError> {
        math::add(self.timeline_start, self.duration)
    }

    pub(crate) fn try_source_out(&self) -> Result<Time, EditError> {
        math::add(self.source_in, math::mul(self.duration, self.speed)?)
    }
}

/// A versioned clip operation (grade, effect, transform), kept opaque by the timeline.
///
/// Operations this build does not understand are saved back unchanged, including fields it
/// does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    /// Stable within its clip. A split copies operations, IDs included, to both pieces.
    pub id: u64,
    /// For example `"color.grade"`.
    pub kind: String,
    pub version: u32,
    #[serde(default)]
    pub params: Value,
    #[serde(flatten)]
    pub(crate) extra: Map<String, Value>,
}

impl Operation {
    pub fn new(id: u64, kind: impl Into<String>, version: u32, params: Value) -> Operation {
        Operation {
            id,
            kind: kind.into(),
            version,
            params,
            extra: Map::new(),
        }
    }
}
