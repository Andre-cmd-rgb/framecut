//! Media resolved once per mode and interned as sources.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

use fc_core::{MediaId, Rational, Time};
use fc_power::PreviewCeiling;

use super::{Input, PicIx, PictureState, Request, Slot, SourceId};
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

impl SourceEntry {
    /// The media time to ask a decoder for, to show `source_time` of a clip playing at `speed`.
    /// Playback, export and the pictures prepared ahead of a cut all go by it. It allows for
    /// rounded timestamps ([`RoundedTimes::time_for`]).
    ///
    /// [`RoundedTimes::time_for`]: crate::RoundedTimes::time_for
    pub fn media_time(&self, source_time: Time, speed: Rational) -> Time {
        let at = self.resolved.start + source_time;
        let rounded = &self.resolved.rounded;
        rounded
            .as_ref()
            .map_or(at, |times| times.time_for(at, speed))
    }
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
}

impl Sources {
    pub fn new(mode: Resolve) -> Sources {
        Sources {
            mode,
            media: HashMap::new(),
            entries: Vec::new(),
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
    }

    /// Asks again for every media from now on, but keeps the IDs of answers that come out the
    /// same: for a resolver replaced with a newer snapshot of the same library.
    pub fn refresh(&mut self) {
        self.media.clear();
    }

    /// The media resolved to `source` so far: more than one when they share a file.
    pub(crate) fn media_of(&self, source: SourceId) -> impl Iterator<Item = MediaId> + '_ {
        self.media
            .iter()
            .filter(move |(_, ix)| ix.is_some_and(|i| self.entries[i].id == source))
            .map(|(media, _)| *media)
    }

    /// Records that `media` is offline, found out elsewhere (by the opener thread).
    pub(crate) fn insert_offline(&mut self, media: MediaId) {
        self.media.insert(media, None);
    }

    /// The source `media` plays from, resolving it the first time it is asked for (which may
    /// probe files). `None` when it is offline.
    pub fn resolve(
        &mut self,
        media: MediaId,
        resolver: &dyn SourceResolver,
    ) -> Option<&SourceEntry> {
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
        // IDs are process-wide. Other workers can intern sources between two of ours.
        let ix = self.entries.binary_search_by_key(&id, |e| e.id).ok()?;
        Some(&self.entries[ix])
    }

    /// Resolves the slot's requests: sets each one's source and wanted presentation time
    /// ([`SourceEntry::media_time`]), mirrors that time into the file sides, and
    /// marks offline media's pictures. Media already resolved costs a lookup.
    pub fn resolve_slot(&mut self, slot: &mut Slot, resolver: &dyn SourceResolver) {
        let Slot {
            layers,
            requests,
            pictures,
            error,
            ..
        } = slot;
        // Different media can resolve to the same file. Rebuild the distinct requests in
        // place from the sides so a relink can also separate a previously shared picture.
        let mut count = 0;
        let mut changed = false;
        for layer in layers.iter_mut() {
            for (i, side) in layer.sides_mut().enumerate() {
                let Input::File {
                    media,
                    run,
                    wanted_pts,
                    picture,
                    ..
                } = &mut side.input
                else {
                    continue;
                };
                let entry = self.resolve(*media, resolver);
                let source = entry.map(|e| e.id);
                *wanted_pts = entry.map_or(side.source_time, |e| {
                    e.media_time(side.source_time, side.speed)
                });
                let request = Request {
                    run: *run,
                    clip: side.clip,
                    media: *media,
                    source_time: side.source_time,
                    source,
                    wanted_pts: *wanted_pts,
                };
                if let Some(ix) = requests[..count].iter().position(|r| {
                    r.source == source
                        && r.wanted_pts == *wanted_pts
                        && (source.is_some() || r.media == *media)
                }) {
                    *picture = PicIx(ix as u16);
                    if i == 1 {
                        requests[ix] = request; // the incoming cursor continues
                    }
                    continue;
                }
                *picture = PicIx(count as u16);
                if count == requests.len() {
                    requests.push(request);
                    pictures.push(PictureState::Pending);
                    changed = true;
                } else {
                    let old = &mut requests[count];
                    if old.source != source || old.wanted_pts != *wanted_pts {
                        pictures[count] = PictureState::Pending;
                        changed = true;
                    }
                    *old = request;
                }
                if source.is_none() {
                    pictures[count] = PictureState::Offline;
                }
                count += 1;
            }
        }
        if changed || count != requests.len() {
            *error = None;
        }
        requests.truncate(count);
        pictures.truncate(count);
        if error.is_none() {
            // Relinking one side can clear its old error while another side is still
            // failed. Decoding skips sealed pictures, so keep that failure visible.
            *error = requests
                .iter()
                .zip(pictures)
                .find_map(|(r, state)| match state {
                    PictureState::Offline => Some(format!("{} is offline", r.media)),
                    PictureState::Failed(message) => Some(message.to_string()),
                    _ => None,
                });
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
        // A pool, held slot or still can outlive the Sources that produced its keys.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = SourceId(
            NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
                .expect("source IDs exhausted"),
        );
        self.entries.push(SourceEntry { id, resolved });
        self.entries.len() - 1
    }
}

fn same_source(a: &ResolvedSource, b: &ResolvedSource) -> bool {
    a.path == b.path
        && a.stream == b.stream
        && a.is_proxy == b.is_proxy
        && a.start == b.start
        && a.rounded == b.rounded
        && a.rotation == b.rotation
        && a.pixel_aspect == b.pixel_aspect
        && a.color == b.color
}
