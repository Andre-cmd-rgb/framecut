//! Applying edits, undo and redo.
//!
//! Each step keeps what the edit changed ([`Patch`]), so a long history of a large film stays
//! small. A step that changed media references ([`Project::update_media`],
//! [`Project::remove_media`]) keeps those references instead.

use std::collections::{HashSet, VecDeque};
use std::fmt;

use fc_core::MediaId;

use crate::edit;
use crate::model::{MediaRef, Project, Sequence};
use crate::patch::{self, Patch};
use crate::{Created, Edit, EditError};

/// Undo steps kept by default.
pub const DEFAULT_UNDO_LIMIT: usize = 1000;

#[derive(Clone)]
pub(crate) struct History {
    undo: VecDeque<Step>,
    redo: Vec<Step>,
    limit: usize,
}

#[derive(Clone)]
struct Step {
    label: &'static str,
    change: Change,
}

/// What a step changed, leading to its other state: before the edit on the undo stack, after
/// it on the redo stack.
#[derive(Clone)]
enum Change {
    Sequence {
        index: usize,
        patch: Patch,
    },
    Media(Vec<MediaRef>),
    /// References that are out of the project, with their places in its list.
    Removed(Vec<(usize, MediaRef)>),
    /// References a removal takes out when it is done again.
    Listed(Vec<MediaId>),
}

impl Change {
    fn sources(&self) -> Vec<MediaId> {
        match self {
            Change::Sequence { .. } => Vec::new(),
            Change::Media(refs) => refs.iter().map(|m| m.id).collect(),
            Change::Removed(refs) => refs.iter().map(|(_, m)| m.id).collect(),
            Change::Listed(ids) => ids.clone(),
        }
    }
}

impl Default for History {
    fn default() -> Self {
        History {
            undo: VecDeque::new(),
            redo: Vec::new(),
            limit: DEFAULT_UNDO_LIMIT,
        }
    }
}

impl fmt::Debug for History {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("History")
            .field("undo_steps", &self.undo.len())
            .field("redo_steps", &self.redo.len())
            .field("limit", &self.limit)
            .finish()
    }
}

impl Project {
    /// Applies `edit` to sequence `sequence` as one undo step and returns the IDs it created.
    ///
    /// On error nothing changes. An edit that changes nothing adds no undo step.
    pub fn apply(&mut self, sequence: usize, edit: Edit) -> Result<Created, EditError> {
        self.apply_step(sequence, edit, None)
    }

    /// [`Project::apply`], with the undo step called `label` instead of after the edit: a cut is
    /// a [`Edit::Delete`] and a duplicate a [`Edit::Paste`], but not to who made them.
    pub fn apply_as(
        &mut self,
        label: &'static str,
        sequence: usize,
        edit: Edit,
    ) -> Result<Created, EditError> {
        self.apply_step(sequence, edit, Some(label))
    }

    fn apply_step(
        &mut self,
        sequence: usize,
        edit: Edit,
        label: Option<&'static str>,
    ) -> Result<Created, EditError> {
        let old = self
            .sequences
            .get(sequence)
            .ok_or(EditError::NoSuchSequence(sequence))?;
        // An edit can allocate IDs before a later check fails (e.g. creating a track
        // before placing its title). Publish the allocator only on success.
        let mut ids = self.ids.clone();
        let (work, created) = edit::apply_checked(old, &mut ids, &self.media, &edit)?;
        self.ids = ids;
        if work == *old {
            return Ok(created);
        }
        let label = label.unwrap_or_else(|| edit.label_on(old));
        let patch = Patch::between(old, &work);
        self.sequences[sequence] = work;
        self.record(
            label,
            Change::Sequence {
                index: sequence,
                patch,
            },
        );
        Ok(created)
    }

    /// Replaces media references (matched by [`MediaRef::id`]) as one undo step called
    /// `label`: pointing sources at files that moved, choosing how clips' colors are read.
    /// Edit clones of [`Project::media_ref`] and pass them here; [`Project::media_mut`] is for
    /// what the catalog measured, which is not the user's to undo.
    ///
    /// Undo restores each reference whole, so what `media_mut` wrote to it since goes back
    /// too: the catalog writes what it knows again after an undo or a redo.
    ///
    /// Returns whether anything changed; a call that changes nothing adds no undo step. An
    /// unknown ID ([`EditError::NoSuchMedia`]) or one named twice
    /// ([`EditError::DuplicateId`]) is refused and nothing changes. Source ranges are not
    /// checked against new durations: clips on the timeline stay as they are.
    pub fn update_media(
        &mut self,
        label: &'static str,
        media: Vec<MediaRef>,
    ) -> Result<bool, EditError> {
        let mut changed: Vec<MediaRef> = Vec::new();
        let mut named = HashSet::new();
        for m in media {
            let old = self.media_ref(m.id).ok_or(EditError::NoSuchMedia(m.id))?;
            if !named.insert(m.id) {
                return Err(EditError::DuplicateId(m.id.to_string()));
            }
            if *old != m {
                changed.push(m);
            }
        }
        if changed.is_empty() {
            return Ok(false);
        }
        self.swap_media(&mut changed);
        self.record(label, Change::Media(changed));
        Ok(true)
    }

    /// Takes the sources `media` out of the project as one undo step called `label`; undo puts
    /// each back in its place, with the ID it had.
    ///
    /// Returns whether there was anything to remove. An unknown ID ([`EditError::NoSuchMedia`])
    /// or a source that clips of any sequence use ([`EditError::MediaInUse`]) is refused and
    /// nothing changes.
    pub fn remove_media(
        &mut self,
        label: &'static str,
        media: &[MediaId],
    ) -> Result<bool, EditError> {
        for id in media {
            self.media_ref(*id).ok_or(EditError::NoSuchMedia(*id))?;
        }
        let ids: HashSet<MediaId> = media.iter().copied().collect();
        let used = self
            .sequences
            .iter()
            .flat_map(|s| s.tracks())
            .flat_map(|t| t.clips())
            .find(|c| ids.contains(&c.media));
        if let Some(clip) = used {
            return Err(EditError::MediaInUse(clip.media));
        }
        if ids.is_empty() {
            return Ok(false);
        }
        let removed = self.take_media(&ids);
        self.record(label, Change::Removed(removed));
        Ok(true)
    }

    fn take_media(&mut self, ids: &HashSet<MediaId>) -> Vec<(usize, MediaRef)> {
        let all = std::mem::take(&mut self.media).into_iter().enumerate();
        let (gone, kept): (Vec<_>, Vec<_>) = all.partition(|(_, m)| ids.contains(&m.id));
        self.media = kept.into_iter().map(|(_, m)| m).collect();
        gone
    }

    fn record(&mut self, label: &'static str, change: Change) {
        self.revision += 1;
        let history = &mut self.history;
        history.redo.clear();
        history.undo.push_back(Step { label, change });
        while history.undo.len() > history.limit {
            history.undo.pop_front();
        }
    }

    /// Exchanges `media` with the project's references of the same IDs. They exist: removing one
    /// is a step of its own, undone before any step that came earlier.
    fn swap_media(&mut self, media: &mut [MediaRef]) {
        for other in media {
            if let Some(m) = self.media.iter_mut().find(|m| m.id == other.id) {
                std::mem::swap(m, other);
            }
        }
    }

    fn swap(&mut self, change: &mut Change) {
        match change {
            Change::Sequence { index, patch } => {
                let now = patch::patched(self, *index);
                let other = patch.apply(now);
                *patch = Patch::between(now, &other);
                *now = other;
            }
            Change::Media(media) => self.swap_media(media),
            Change::Removed(refs) => {
                let ids = refs.iter().map(|(_, m)| m.id).collect();
                for (at, m) in refs.drain(..) {
                    self.media.insert(at.min(self.media.len()), m);
                }
                *change = Change::Listed(ids);
            }
            Change::Listed(ids) => {
                let ids: HashSet<MediaId> = ids.iter().copied().collect();
                *change = Change::Removed(self.take_media(&ids));
            }
        }
    }

    /// What [`Project::apply`] would do with `edit` on sequence `sequence`, without doing it:
    /// the sequence it would leave and the IDs it would create (the same IDs `apply` hands out
    /// if called next), or the error it would return. The project and its undo history stay
    /// as they are.
    ///
    /// Cheap enough to call on every step of a drag: it copies only the tracks the edit
    /// changes (the result shares the others with the project, copy-on-write) and checks the
    /// result as `apply` does. Nothing else in the project is copied.
    pub fn preview(&self, sequence: usize, edit: &Edit) -> Result<(Sequence, Created), EditError> {
        let old = self
            .sequences
            .get(sequence)
            .ok_or(EditError::NoSuchSequence(sequence))?;
        let mut ids = self.ids.clone();
        edit::apply_checked(old, &mut ids, &self.media, edit)
    }

    /// Reverts the last applied edit. Returns `false` if there is nothing to undo.
    pub fn undo(&mut self) -> bool {
        let Some(mut step) = self.history.undo.pop_back() else {
            return false;
        };
        self.swap(&mut step.change);
        self.revision += 1;
        self.history.redo.push(step);
        true
    }

    /// Reapplies the last undone edit. Returns `false` if there is nothing to redo.
    pub fn redo(&mut self) -> bool {
        let Some(mut step) = self.history.redo.pop() else {
            return false;
        };
        self.swap(&mut step.change);
        self.revision += 1;
        self.history.undo.push_back(step);
        true
    }

    /// Forgets the undone edits, as applying another one does: nothing is left to redo.
    pub fn clear_redo(&mut self) {
        self.history.redo.clear();
    }

    /// Label of the edit [`Project::undo`] would revert.
    pub fn undo_label(&self) -> Option<&'static str> {
        self.history.undo.back().map(|s| s.label)
    }

    /// Label of the edit [`Project::redo`] would reapply.
    pub fn redo_label(&self) -> Option<&'static str> {
        self.history.redo.last().map(|s| s.label)
    }

    /// The sources whose references [`Project::undo`] would change, put back or take out; empty
    /// for an edit on a timeline.
    pub fn undo_sources(&self) -> Vec<MediaId> {
        let step = self.history.undo.back();
        step.map_or_else(Vec::new, |s| s.change.sources())
    }

    /// The sources whose references [`Project::redo`] would change, put back or take out.
    pub fn redo_sources(&self) -> Vec<MediaId> {
        let step = self.history.redo.last();
        step.map_or_else(Vec::new, |s| s.change.sources())
    }

    /// Keeps at most `limit` undo steps, dropping the oldest.
    pub fn set_undo_limit(&mut self, limit: usize) {
        self.history.limit = limit;
        while self.history.undo.len() > limit {
            self.history.undo.pop_front();
        }
    }
}
