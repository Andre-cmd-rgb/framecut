//! "What would this edit do?" for drags: the resulting sequence (to draw and to show in the
//! viewer), the transitions it would remove (to dim them) and the exact refusal (to stop at a
//! limit), without recording anything.
//!
//! Until fc-timeline has `Project::preview`, this applies the edit to a clone of the project.
//! Tracks are shared copy-on-write, so the clone copies only what the edit changes. Drags ask
//! through [`PreviewCache`], so the edit runs only when the frame-snapped edit changes, never
//! on every mouse move.
#![allow(
    dead_code,
    reason = "the trim, roll and transition drags (spec chunks 4, 5, 9) use it; tests do meanwhile"
)]

use fc_timeline::{Created, Edit, EditError, Project, Sequence};

/// The result of `edit` on sequence `seq` of `project`, which stays unchanged.
pub fn preview(
    project: &Project,
    seq: usize,
    edit: &Edit,
) -> Result<(Sequence, Created), EditError> {
    let mut copy = project.clone();
    let created = copy.apply(seq, edit.clone())?;
    let sequence = copy
        .sequence(seq)
        .cloned()
        .ok_or(EditError::NoSuchSequence(seq))?;
    Ok((sequence, created))
}

pub type PreviewResult = Result<(Sequence, Created), EditError>;

/// The last preview of one drag. Keyed by the project's generation (see
/// `ProjectFile::generation`), the sequence and the edit, so it is computed again only when one
/// of them changes.
#[derive(Debug, Default)]
pub struct PreviewCache {
    last: Option<(u64, usize, Edit, PreviewResult)>,
    /// How many previews were computed, for tests.
    computed: u64,
}

impl PreviewCache {
    /// The preview of `edit`, computed only if it differs from the last one asked for.
    pub fn get(
        &mut self,
        project: &Project,
        generation: u64,
        seq: usize,
        edit: &Edit,
    ) -> &PreviewResult {
        let fresh = self
            .last
            .as_ref()
            .is_some_and(|(g, s, e, _)| *g == generation && *s == seq && e == edit);
        if !fresh {
            self.computed += 1;
            let result = preview(project, seq, edit);
            self.last = Some((generation, seq, edit.clone(), result));
        }
        &self.last.as_ref().expect("just set").3
    }

    /// Forgets the last preview (the drag ended).
    pub fn clear(&mut self) {
        self.last = None;
    }

    pub fn computed(&self) -> u64 {
        self.computed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_timeline::{Edge, TrackKind};

    #[test]
    fn previews_change_nothing_and_are_computed_once_per_edit() {
        let project = crate::demo::demo().project;
        let before = project.to_json().unwrap();
        let undo = project.undo_label();
        let seq = project.sequence(0).unwrap();
        let v1: Vec<_> = seq
            .tracks_of(TrackKind::Video)
            .next()
            .unwrap()
            .clips()
            .iter()
            .map(|c| c.id)
            .collect();
        let one = FrameRate::FPS_24.frame_duration();
        let trim = |frames: i64| Edit::Trim {
            clip: v1[0],
            edge: Edge::Out,
            delta: one.scale(fc_core::Rational::from_int(frames)),
            with_linked: true,
        };

        let mut cache = PreviewCache::default();
        let (shown, created) = cache.get(&project, 1, 0, &trim(-3)).clone().unwrap();
        let old = seq.clip(v1[0]).unwrap().duration;
        assert_eq!(
            shown.clip(v1[0]).unwrap().duration,
            old - one.scale(fc_core::Rational::from_int(3))
        );
        assert!(created.removed_transitions.is_empty());
        // Asking again for the same edit (the mouse moved within the frame) reuses it.
        let _ = cache.get(&project, 1, 0, &trim(-3));
        assert_eq!(cache.computed(), 1);
        let _ = cache.get(&project, 1, 0, &trim(-4));
        assert_eq!(cache.computed(), 2);
        // A refused edit reports the model's exact reason.
        let refused = cache.get(&project, 1, 0, &trim(10_000)).clone();
        assert!(
            matches!(
                refused,
                Err(EditError::Overlap { .. } | EditError::OutsideMedia { .. })
            ),
            "{refused:?}"
        );
        // A new project generation computes again even for the same edit.
        let _ = cache.get(&project, 2, 0, &trim(10_000));
        assert_eq!(cache.computed(), 4);
        cache.clear();
        let _ = cache.get(&project, 2, 0, &trim(-3));
        assert_eq!(cache.computed(), 5);

        // The project itself never changed and recorded no undo step.
        assert_eq!(project.to_json().unwrap(), before);
        assert_eq!(project.undo_label(), undo);
    }
}
