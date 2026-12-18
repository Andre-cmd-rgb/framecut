//! Media resolved once per mode and interned as sources.

use std::collections::HashMap;

use fc_core::MediaId;
use fc_power::PreviewCeiling;

use super::{Input, PictureState, Slot, SourceId};
use crate::resolve::{ResolvedSource, SourceResolver};

/// Which file a media plays from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Resolve {
    /// Playback: the cheapest verified source under the profile's ceiling.
    Preview(PreviewCeiling),
    /// Export and full-quality inspection.
    Original,
}

/// A resolved source and its interned identity.
#[derive(Debug, Clone)]
pub struct SourceEntry {
    pub id: SourceId,
    pub resolved: ResolvedSource,
}

/// Resolves each media once and interns the answers: the same file, stream, proxy choice,
/// time origin and color always get the same [`SourceId`] until [`Sources::invalidate`].
/// Offline media is remembered too, so it isn't resolved again every frame. Owned by one
/// worker (the decode thread, or export's render thread).
#[derive(Debug)]
pub struct Sources {
    mode: Resolve,
    media: HashMap<MediaId, Option<usize>>,
    entries: Vec<SourceEntry>,
    /// The ID of `entries[0]`.
    base: u32,
    next: u32,
}

impl Sources {
    pub fn new(mode: Resolve) -> Sources {
        Sources {
            mode,
            media: HashMap::new(),
            entries: Vec::new(),
            base: 0,
            next: 0,
        }
    }

    pub fn mode(&self) -> Resolve {
        self.mode
    }

    /// Resolves again under another mode (a new ceiling). Answers that come out the same keep
    /// their IDs, so their sessions and pictures stay valid.
    pub fn set_mode(&mut self, mode: Resolve) {
        if mode != self.mode {
            self.mode = mode;
            self.media.clear();
        }
    }

    /// Forgets every answer and hands out new IDs from now on: for a relink, or a resolver
    /// replaced with one that may answer differently for the same file.
    pub fn invalidate(&mut self) {
        self.media.clear();
        self.entries.clear();
        self.base = self.next;
    }

    /// The source `media` plays from, resolving it the first time it is asked for (which may
    /// probe files). `None` when it is offline.
    pub fn resolve(&mut self, media: MediaId, resolver: &dyn SourceResolver) -> Option<&SourceEntry> {
        let ix = self.index_of(media, resolver)?;
        self.entries.get(ix)
    }

    /// Records an answer resolved elsewhere (by the opener thread) and returns its ID.
    pub fn insert(&mut self, media: MediaId, resolved: ResolvedSource) -> SourceId {
        let ix = self.intern(resolved);
        self.media.insert(media, Some(ix));
        self.entries[ix].id
    }

    /// The source `media` resolved to, if it has been resolved.
    pub fn known(&self, media: MediaId) -> Option<Option<&SourceEntry>> {
        self.media
            .get(&media)
            .map(|ix| ix.and_then(|i| self.entries.get(i)))
    }

    pub fn get(&self, id: SourceId) -> Option<&SourceEntry> {
        let ix = id.0.checked_sub(self.base)?;
        self.entries.get(ix as usize)
    }

    /// Resolves the slot's requests: sets each one's source and wanted presentation time
    /// (the source's start plus the source time), mirrors that time into the file sides, and
    /// marks offline media's pictures. Media already resolved costs a lookup.
    pub fn resolve_slot(&mut self, slot: &mut Slot, resolver: &dyn SourceResolver) {
        let Slot {
            layers,
            requests,
            pictures,
            error,
            ..
        } = slot;
        for (request, picture) in requests.iter_mut().zip(pictures.iter_mut()) {
            match self.index_of(request.media, resolver) {
                Some(ix) => {
                    let entry = &self.entries[ix];
                    request.source = Some(entry.id);
                    request.wanted_pts = entry.resolved.start + request.source_time;
                }
                None => {
                    request.source = None;
                    *picture = PictureState::Offline;
                    if error.is_none() {
                        *error = Some(format!("{} is offline", request.media));
                    }
                }
            }
        }
        for layer in layers.iter_mut() {
            for side in layer.sides_mut() {
                if let Input::File {
                    wanted_pts,
                    picture,
                    ..
                } = &mut side.input
                    && let Some(r) = requests.get(usize::from(picture.0))
                {
                    *wanted_pts = r.wanted_pts;
                }
            }
        }
    }

    fn index_of(&mut self, media: MediaId, resolver: &dyn SourceResolver) -> Option<usize> {
        if let Some(&known) = self.media.get(&media) {
            return known;
        }
        let resolved = match self.mode {
            Resolve::Preview(ceiling) => resolver.preview(media, ceiling),
            Resolve::Original => resolver.original(media),
        };
        let ix = resolved.map(|r| self.intern(r));
        self.media.insert(media, ix);
        ix
    }

    fn intern(&mut self, resolved: ResolvedSource) -> usize {
        if let Some(ix) = self
            .entries
            .iter()
            .position(|e| same_source(&e.resolved, &resolved))
        {
            return ix;
        }
        let id = SourceId(self.next);
        self.next += 1;
        self.entries.push(SourceEntry { id, resolved });
        self.entries.len() - 1
    }
}

fn same_source(a: &ResolvedSource, b: &ResolvedSource) -> bool {
    a.path == b.path
        && a.stream == b.stream
        && a.is_proxy == b.is_proxy
        && a.start == b.start
        && a.rotation == b.rotation
        && a.pixel_aspect == b.pixel_aspect
        && a.color == b.color
}
