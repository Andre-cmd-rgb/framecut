//! What transition commands do, worked out from the project alone: which cut a command means,
//! what fits there when the clips have few spare frames, and the words for it.

use fc_timeline::{Created, Edit};

/// Whether `edit` names the transitions it removes, or their whole track: nothing to explain.
fn removes_by_name(edit: &Edit) -> bool {
    match edit {
        Edit::RemoveTransition { .. } | Edit::RemoveTrack { .. } => true,
        Edit::Batch { edits } => edits.iter().all(removes_by_name),
        _ => false,
    }
}

/// What the status bar says when `edit` took transitions with it that it didn't name.
pub fn removed_notice(edit: &Edit, created: &Created) -> Option<String> {
    let label = edit.label();
    match created.removed_transitions.len() {
        _ if removes_by_name(edit) => None,
        0 => None,
        1 => Some(format!(
            "{label}: removed 1 transition whose clips no longer meet."
        )),
        n => Some(format!(
            "{label}: removed {n} transitions whose clips no longer meet."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_timeline::TransitionId;

    #[test]
    fn removed_transitions_are_explained_unless_the_edit_named_them() {
        let removed = |n: u64| Created {
            removed_transitions: (0..n).map(TransitionId).collect(),
            ..Created::default()
        };
        let clip = fc_core::ClipId(7);
        let delete = Edit::RippleDelete {
            clip,
            with_linked: true,
        };
        assert_eq!(removed_notice(&delete, &removed(0)), None);
        assert_eq!(
            removed_notice(&delete, &removed(1)).as_deref(),
            Some("Ripple delete: removed 1 transition whose clips no longer meet.")
        );
        let both = Edit::Batch {
            edits: vec![delete.clone(), delete],
        };
        assert_eq!(
            removed_notice(&both, &removed(3)).as_deref(),
            Some("Ripple delete: removed 3 transitions whose clips no longer meet.")
        );
        let named = Edit::RemoveTransition {
            transition: TransitionId(1),
            with_linked: true,
        };
        assert_eq!(removed_notice(&named, &removed(2)), None);
        let track = Edit::RemoveTrack {
            track: fc_core::TrackId(1),
        };
        assert_eq!(removed_notice(&track, &removed(2)), None);
        let tracks = Edit::Batch { edits: vec![track] };
        assert_eq!(removed_notice(&tracks, &removed(2)), None);
    }
}
