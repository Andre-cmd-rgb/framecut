//! Which keys of some commands are held down.
//!
//! GPUI repeats an action while its key is held. For the transport that would turn a held L
//! into 8× within a second, and a held Space into a stutter, so repeats of those are told
//! from presses. And with K held, J and L step single frames.
//!
//! A held key also cuts, deletes, or pastes a grade, a second time, when there is nothing left
//! to do: that is not worth a message, which would replace the one about what was done.
//!
//! macOS doesn't say when a key is let go of while Cmd is down. So for commands with Cmd, being
//! held may only decide what is said, never whether the command runs.
//!
//! Only keys are followed, not actions run from the palette or a button: those end by
//! themselves.

use gpui::{Action, Context, KeyUpEvent, KeystrokeEvent, Window};

use crate::commands::{
    CutClips, DeleteSelection, PasteGrade, PlayPause, RemoveMedia, RippleDelete, ShuttleForward,
    ShuttleReverse, ShuttleStop,
};
use crate::workspace::Workspace;

/// The actions followed whose key is down, each with its key.
#[derive(Debug, Default)]
pub struct HeldKeys(Vec<(&'static str, String)>);

impl HeldKeys {
    fn pressed(&mut self, action: &'static str, key: &str) {
        if !self.0.iter().any(|(a, _)| *a == action) {
            self.0.push((action, key.to_string()));
        }
    }

    fn released(&mut self, key: &str) {
        self.0.retain(|(_, k)| k != key);
    }

    /// Whether the key of action `A` was already down before this press.
    pub fn holds<A: Action>(&self) -> bool {
        self.0.iter().any(|(a, _)| *a == A::name_for_type())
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
        let Some(action) = e.action.as_ref().map(|a| a.name()) else {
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
