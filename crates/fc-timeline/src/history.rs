//! Applying edits, undo and redo.
//!
//! Each step keeps the sequence as it was before the edit. Tracks are shared copy-on-write, so
//! a step only holds copies of the tracks that edit changed. A step that changed media
//! references ([`Project::update_media`]) keeps those references instead.

use std::collections::VecDeque;
use std::fmt;

use crate::edit;
use crate::model::{MediaRef, Project, Sequence};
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

/// What a step changed, holding its other state: before the edit on the undo stack, after it
/// on the redo stack.
#[derive(Clone)]
enum Change {
    Sequence { index: usize, state: Sequence },
    Media(Vec<MediaRef>),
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
        let before = std::mem::replace(&mut self.sequences[sequence], work);
        self.record(
            edit.label(),
            Change::Sequence {
                index: sequence,
                state: before,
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
        for m in media {
            let old = self.media_ref(m.id).ok_or(EditError::NoSuchMedia(m.id))?;
            if changed.iter().any(|c| c.id == m.id) {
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

    fn record(&mut self, label: &'static str, change: Change) {
        self.revision += 1;
        let history = &mut self.history;
        history.redo.clear();
        history.undo.push_back(Step { label, change });
        while history.undo.len() > history.limit {
            history.undo.pop_front();
        }
    }

    /// Exchanges `media` with the project's references of the same IDs. References are never
    /// removed, so a step's always exist.
    fn swap_media(&mut self, media: &mut [MediaRef]) {
        for other in media {
            if let Some(m) = self.media.iter_mut().find(|m| m.id == other.id) {
                std::mem::swap(m, other);
            }
        }
    }

    fn swap(&mut self, change: &mut Change) {
        match change {
            Change::Sequence { index, state } => {
                std::mem::swap(&mut self.sequences[*index], state);
            }
            Change::Media(media) => self.swap_media(media),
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

    /// Label of the edit [`Project::undo`] would revert.
    pub fn undo_label(&self) -> Option<&'static str> {
        self.history.undo.back().map(|s| s.label)
    }

    /// Label of the edit [`Project::redo`] would reapply.
    pub fn redo_label(&self) -> Option<&'static str> {
        self.history.redo.last().map(|s| s.label)
    }

    /// Keeps at most `limit` undo steps, dropping the oldest.
    pub fn set_undo_limit(&mut self, limit: usize) {
        self.history.limit = limit;
        while self.history.undo.len() > limit {
            self.history.undo.pop_front();
        }
    }
}
