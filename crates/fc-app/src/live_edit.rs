//! An uncommitted change shown everywhere it will show once it is made: a level being dragged,
//! a title being typed. The model works out the resulting sequence
//! ([`crate::edit_preview`]); the viewer plays it in place of the project's, and the lanes and
//! the inspector read their clips from it. Nothing is recorded until the change ends as one
//! edit ([`Workspace::finish_live`]).
//!
//! Changes come as fast as the pointer moves; the sequence is worked out and handed to the
//! engine at most once per drawn frame, and while the timeline plays at most ten times a
//! second.

use std::time::{Duration, Instant};

use fc_core::ClipId;
use fc_timeline::{Clip, Created, Edit, Sequence, Track};
use gpui::Context;

use crate::edit_preview;
use crate::transport::Program;
use crate::workspace::Workspace;

/// While playing, the engine takes a new timeline at most this often. The redraws of the
/// moving playhead bring the last one, so nothing has to wake up for it.
const PLAYING_INTERVAL: Duration = Duration::from_millis(100);

/// The change shown now, if any.
#[derive(Debug, Default)]
pub struct LiveEdit {
    edit: Option<Edit>,
    /// The sequence with `edit` applied, worked out with the next frame.
    result: Option<Sequence>,
    /// The engine doesn't show `edit` (or its end) yet.
    pending: bool,
    /// The engine shows a preview, not the project.
    in_viewer: bool,
    sent: Option<Instant>,
    /// Bumped with every change of `result`, for the cached panels.
    rev: u64,
}

impl LiveEdit {
    /// What the cached panels show of it.
    pub fn key(&self) -> (bool, u64) {
        (self.result.is_some(), self.rev)
    }

    /// Whether a change is shown now.
    pub fn is_shown(&self) -> bool {
        self.edit.is_some()
    }

    /// The project's own timeline went to the engine: a change still shown follows again.
    pub fn reloaded(&mut self) {
        self.in_viewer = false;
        self.pending = self.edit.is_some();
    }

    /// Whether a preview may go to the engine now.
    fn due(&self, playing: bool, now: Instant) -> bool {
        self.pending
            && !(playing
                && self
                    .sent
                    .is_some_and(|t| now.saturating_duration_since(t) < PLAYING_INTERVAL))
    }
}

impl Workspace {
    /// Shows `edit` with the next frame, in place of the one shown before. `None`: the change
    /// is back where it started, so the project shows as it is.
    pub fn show_live(&mut self, edit: Option<Edit>, cx: &mut Context<Self>) {
        if self.live.edit == edit {
            return;
        }
        self.live.result =
            edit.as_ref().and_then(
                |e| match edit_preview::preview(&self.project, self.seq, e) {
                    Ok((seq, _)) => Some(seq),
                    // The controls stop at the model's limits; a refusal shows when it is applied.
                    Err(e) => {
                        log::warn!("no preview: {e}");
                        None
                    }
                },
            );
        self.live.edit = edit;
        self.live.pending = true;
        self.live.rev += 1;
        cx.notify();
    }

    /// Ends the change: makes `edit` one undo step, or with `None` puts everything back.
    pub fn finish_live(&mut self, edit: Option<Edit>, cx: &mut Context<Self>) -> Option<Created> {
        self.live.edit = None;
        self.live.result = None;
        self.live.pending = false;
        self.live.rev += 1;
        let created = edit.and_then(|e| self.apply_edit(e, cx));
        // Applying reloaded the timeline; dropping the change, or a refusal, did not.
        if self.live.in_viewer {
            self.reload_timeline_program();
        }
        cx.notify();
        created
    }

    /// Sends the change to the engine. Called once per drawn frame, like the scrub's seek.
    pub(crate) fn flush_live(&mut self) {
        let now = Instant::now();
        if !self.live.due(!self.timeline_rate.is_zero(), now) {
            return;
        }
        self.live.pending = false;
        let (Some(edit), Some(seq)) = (&self.live.edit, &self.live.result) else {
            if self.live.in_viewer {
                self.reload_timeline_program();
            }
            return;
        };
        // Before/after keeps comparing with the ungraded timeline.
        let ungraded = self.grade.bypass.then(|| {
            let mut copy = self.project.clone();
            copy.apply(self.seq, edit.clone()).ok()?;
            crate::grade::without_grades(&copy, self.seq)
        });
        let seq = ungraded.flatten().unwrap_or_else(|| seq.clone());
        self.timeline_transport.load(Program::Timeline(seq));
        self.live.in_viewer = true;
        self.live.sent = Some(now);
    }

    /// The timeline with the live change, while one is shown.
    pub(crate) fn live_sequence(&self) -> Option<&Sequence> {
        self.live.result.as_ref()
    }

    /// The clip and its track as the live change leaves them, while one is shown.
    pub(crate) fn live_clip(&self, id: ClipId) -> Option<(&Clip, &Track)> {
        let seq = self.live_sequence()?;
        Some((seq.clip(id)?, seq.track_of(id)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paused, every frame may show the latest change; while playing, the engine gets at most
    /// ten a second and always the last one.
    #[test]
    fn a_playing_engine_is_not_flooded() {
        let start = Instant::now();
        let mut live = LiveEdit::default();
        assert!(!live.due(false, start), "nothing to show");
        live.pending = true;
        live.sent = Some(start);
        let soon = start + Duration::from_millis(16);
        assert!(live.due(false, soon));
        assert!(!live.due(true, soon));
        assert!(live.due(true, start + PLAYING_INTERVAL));
    }

    #[test]
    fn a_reload_shows_a_running_change_again() {
        let mut live = LiveEdit {
            in_viewer: true,
            ..LiveEdit::default()
        };
        live.reloaded();
        assert!(!live.pending && !live.in_viewer);
        live.edit = Some(Edit::Batch { edits: Vec::new() });
        live.reloaded();
        assert!(live.pending, "the change goes to the engine again");
    }
}
