//! Which keys of some commands are held down.
//!
//! GPUI repeats an action while its key is held. For the transport that would turn a held L
//! into 8× within a second, and a held Space into a stutter, so repeats of those are told
//! from presses. And with K held, J and L step single frames.
//!
//! A held key also cuts, deletes, or pastes a grade, a second time, when there is nothing left
//! to do: that is not worth a message, which would replace the one about what was done.
//!
//! Commands that make no sense repeated run once per press ([`ONCE`]): a held S would split,
//! then report that there is nothing to split.
//!
//! macOS doesn't say when a key is let go of while Cmd is down. So for commands with Cmd, being
//! held may only decide what is said, never whether the command runs.
//!
//! Only keys are followed, not actions run from the palette or a button: those end by
//! themselves.

use gpui::{Action, Context, KeyUpEvent, KeystrokeEvent, Window};

use crate::commands::{
    self, CutClips, DeleteSelection, PasteGrade, PlayPause, RemoveMedia, RippleDelete,
    ShuttleForward, ShuttleReverse, ShuttleStop,
};
use crate::workspace::Workspace;

/// Commands that run once however long their key is held. Steps, nudges, zoom, undo and the
/// like repeat.
fn once() -> [&'static str; 27] {
    use commands::*;
    [
        SplitAtPlayhead::name_for_type(),
        MarkIn::name_for_type(),
        MarkOut::name_for_type(),
        ClearMarks::name_for_type(),
        AppendToTimeline::name_for_type(),
        InsertAtPlayhead::name_for_type(),
        OverwriteAtPlayhead::name_for_type(),
        TrimStartToPlayhead::name_for_type(),
        TrimEndToPlayhead::name_for_type(),
        RippleStartToPlayhead::name_for_type(),
        RippleEndToPlayhead::name_for_type(),
        PasteClips::name_for_type(),
        PasteInsert::name_for_type(),
        DuplicateClips::name_for_type(),
        AddCrossDissolve::name_for_type(),
        SwitchEditSide::name_for_type(),
        ToggleSnapping::name_for_type(),
        ToggleLinkedSelection::name_for_type(),
        ToggleViewerSource::name_for_type(),
        ToggleGradeBypass::name_for_type(),
        ToggleMediaBrowser::name_for_type(),
        ToggleInspector::name_for_type(),
        TogglePalette::name_for_type(),
        SelectNearestEditPoint::name_for_type(),
        EditTitleText::name_for_type(),
        SaveProject::name_for_type(),
        ExportPrimary::name_for_type(),
    ]
}

/// The keys down now.
#[derive(Debug, Default)]
pub struct HeldKeys {
    /// The actions followed whose key is down, each with its key.
    down: Vec<(&'static str, String)>,
    /// The action and key pressed last, while it is down: the one a keyboard repeats.
    last: Option<(&'static str, String)>,
    /// Every key down, by the name it was pressed under.
    names: Vec<String>,
}

impl HeldKeys {
    /// `key` went down, or repeats, and ran `action`.
    fn went_down(&mut self, action: Option<&'static str>, key: &str) {
        self.last = action.map(|action| (action, key.to_string()));
        if !self.names.iter().any(|k| k == key) {
            self.names.push(key.to_string());
        }
    }

    fn pressed(&mut self, action: &'static str, key: &str) {
        if !self.down.iter().any(|(a, _)| *a == action) {
            self.down.push((action, key.to_string()));
        }
    }

    fn released(&mut self, key: &str) {
        self.down.retain(|(_, k)| k != key);
        self.last.take_if(|(_, k)| k == key);
        let down = self.names.len();
        self.names.retain(|k| k != key);
        if self.names.len() == down {
            // It went down under another name: with Shift let go of first, `{` comes up as `[`.
            // Which one it was can't be told; one still down repeats once more at worst.
            self.names.clear();
            self.last = None;
        }
    }

    /// Whether this press of `action` is its held key repeating, and the action runs once.
    pub fn ignores_repeat(&self, action: &str) -> bool {
        self.last.as_ref().is_some_and(|(a, _)| *a == action) && once().contains(&action)
    }

    /// Whether the key of action `A` was already down before this press.
    pub fn holds<A: Action>(&self) -> bool {
        self.down.iter().any(|(a, _)| *a == A::name_for_type())
    }

    /// Whether a key that deletes was already down before this press.
    pub fn holds_delete(&self) -> bool {
        self.holds::<DeleteSelection>()
            || self.holds::<RippleDelete>()
            || self.holds::<RemoveMedia>()
    }
}

impl Workspace {
    /// After a keystroke ran its action, if it has one.
    pub(crate) fn key_pressed(
        &mut self,
        e: &KeystrokeEvent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        let action = e.action.as_ref().map(|a| a.name());
        // With Cmd, letting go of the key may go unreported: that never counts as held.
        let told = !e.keystroke.modifiers.platform;
        self.held_keys
            .went_down(action.filter(|_| told), &e.keystroke.key);
        let Some(action) = action else {
            return;
        };
        let followed = [
            PlayPause::name_for_type(),
            ShuttleReverse::name_for_type(),
            ShuttleStop::name_for_type(),
            ShuttleForward::name_for_type(),
            CutClips::name_for_type(),
            PasteGrade::name_for_type(),
            DeleteSelection::name_for_type(),
            RippleDelete::name_for_type(),
            RemoveMedia::name_for_type(),
        ];
        if let Some(action) = followed.into_iter().find(|f| *f == action) {
            self.held_keys.pressed(action, &e.keystroke.key);
        }
    }

    pub(crate) fn key_released(&mut self, e: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.held_keys.released(&e.keystroke.key);
        self.end_key_steps(cx);
    }

    /// The window lost or got the keyboard: a key let go of elsewhere is never reported.
    pub(crate) fn forget_held_keys(&mut self) {
        self.held_keys = HeldKeys::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{
        COMMANDS, NudgeLeft, Redo, SaveProject, SplitAtPlayhead, StepBack, TrimStartToPlayhead,
        Undo, ZoomIn,
    };

    /// A held S split the clip, then said in red that there was nothing to split.
    #[test]
    fn a_held_key_splits_once() {
        let press = |keys: &mut HeldKeys, action, key: &str| keys.went_down(Some(action), key);
        let split = SplitAtPlayhead::name_for_type();
        let mut keys = HeldKeys::default();
        assert!(!keys.ignores_repeat(split));
        press(&mut keys, split, "s");
        assert!(keys.ignores_repeat(split));
        // Another command of the same key, and the same command after its key came up.
        assert!(!keys.ignores_repeat(SaveProject::name_for_type()));
        keys.released("s");
        assert!(!keys.ignores_repeat(split));
        // A key pressed since is the one that repeats.
        press(&mut keys, split, "s");
        press(&mut keys, StepBack::name_for_type(), "left");
        assert!(!keys.ignores_repeat(split));
        // One let go of meanwhile doesn't make the other a new press.
        press(&mut keys, split, "s");
        keys.released("left");
        assert!(keys.ignores_repeat(split));
    }

    /// Shift+[ is pressed as `{`. With Shift let go of first it comes up as `[`, and the trim
    /// never ran again.
    #[test]
    fn a_key_that_comes_up_under_another_name_is_not_held() {
        let trim = TrimStartToPlayhead::name_for_type();
        let mut keys = HeldKeys::default();
        for _ in 0..3 {
            assert!(!keys.ignores_repeat(trim));
            keys.went_down(Some(trim), "{");
            assert!(keys.ignores_repeat(trim));
            keys.released("[");
        }
    }

    #[test]
    fn steps_nudges_zoom_and_undo_repeat() {
        for action in [
            StepBack::name_for_type(),
            NudgeLeft::name_for_type(),
            ZoomIn::name_for_type(),
            Undo::name_for_type(),
            Redo::name_for_type(),
        ] {
            let keys = HeldKeys {
                last: Some((action, "x".into())),
                ..HeldKeys::default()
            };
            assert!(!keys.ignores_repeat(action), "{action}");
        }
        // Every command that runs once has a key to hold.
        for action in once() {
            let command = COMMANDS.iter().find(|c| (c.action)().name() == action);
            assert!(command.is_some_and(|c| !c.keys.is_empty()), "{action}");
        }
    }

    #[test]
    fn a_key_held_on_deletes_once() {
        let mut keys = HeldKeys::default();
        assert!(!keys.holds_delete());
        for action in [
            DeleteSelection::name_for_type(),
            RippleDelete::name_for_type(),
            RemoveMedia::name_for_type(),
        ] {
            keys.pressed(action, "delete");
            assert!(keys.holds_delete(), "{action}");
            keys.released("delete");
            assert!(!keys.holds_delete(), "{action}");
        }
    }

    #[test]
    fn a_key_counts_as_held_until_it_is_let_go() {
        let mut keys = HeldKeys::default();
        assert!(!keys.holds::<ShuttleStop>());
        keys.pressed(ShuttleStop::name_for_type(), "k");
        // The keyboard repeats it, and L goes down meanwhile.
        keys.pressed(ShuttleStop::name_for_type(), "k");
        keys.pressed(ShuttleForward::name_for_type(), "l");
        assert!(keys.holds::<ShuttleStop>() && keys.holds::<ShuttleForward>());
        keys.released("l");
        assert!(keys.holds::<ShuttleStop>() && !keys.holds::<ShuttleForward>());
        keys.released("k");
        assert!(!keys.holds::<ShuttleStop>());
    }
}
