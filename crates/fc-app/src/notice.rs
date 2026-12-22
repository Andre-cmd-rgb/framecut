//! The status bar's notice: one line saying what just happened, sometimes with an action
//! (`Undo`, `Show in folder`).
//!
//! Only one notice shows at a time; a new one replaces it. Each clears itself after a while
//! (one one-shot timer, replaced with the notice) or at the next edit, so an `Undo` button
//! never undoes something other than what its notice describes.

use std::time::Duration;

use gpui::SharedString;

use crate::commands::Run;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
}

/// A text button after the notice that runs a command.
#[derive(Clone, Copy)]
pub struct NoticeAction {
    pub label: &'static str,
    pub run: Run,
}

impl std::fmt::Debug for NoticeAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NoticeAction({})", self.label)
    }
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub text: SharedString,
    pub kind: NoticeKind,
    pub action: Option<NoticeAction>,
    /// Stays at least this long, when longer than the kind's own time.
    hold: Option<Duration>,
}

/// How long an info notice stays.
pub const INFO_TIME: Duration = Duration::from_secs(5);
/// How long an error, or a notice with an action, stays.
pub const LONG_TIME: Duration = Duration::from_secs(10);

impl Notice {
    pub fn info(text: impl Into<SharedString>) -> Notice {
        Notice {
            text: text.into(),
            kind: NoticeKind::Info,
            action: None,
            hold: None,
        }
    }

    pub fn error(text: impl Into<SharedString>) -> Notice {
        Notice {
            kind: NoticeKind::Error,
            ..Notice::info(text)
        }
    }

    pub fn with_action(mut self, label: &'static str, run: Run) -> Notice {
        self.action = Some(NoticeAction { label, run });
        self
    }

    /// Keeps the notice for at least `time` (an info notice that needs reading).
    pub fn held(mut self, time: Duration) -> Notice {
        self.hold = Some(time);
        self
    }

    pub fn is_error(&self) -> bool {
        self.kind == NoticeKind::Error
    }

    /// Info clears after 5 s; errors and notices with an action after 10 s.
    pub fn lifetime(&self) -> Duration {
        let own = if self.is_error() || self.action.is_some() {
            LONG_TIME
        } else {
            INFO_TIME
        };
        self.hold.map_or(own, |h| h.max(own))
    }
}

/// The notice on screen. Each shown notice gets a number, so a timer that fires late can
/// never clear a newer notice.
#[derive(Debug, Default)]
pub struct Notices {
    current: Option<Notice>,
    generation: u64,
}

impl Notices {
    pub fn current(&self) -> Option<&Notice> {
        self.current.as_ref()
    }

    /// The number of the notice on screen.
    pub fn number(&self) -> Option<u64> {
        self.current.as_ref().map(|_| self.generation)
    }

    /// Shows `notice` in place of the one before. Returns its number for [`Notices::expire`].
    pub fn show(&mut self, notice: Notice) -> u64 {
        self.generation += 1;
        self.current = Some(notice);
        self.generation
    }

    /// The timer of notice `generation` ran out: clears it if it is still the one shown.
    /// Returns whether anything was cleared.
    pub fn expire(&mut self, generation: u64) -> bool {
        if generation == self.generation && self.current.is_some() {
            self.current = None;
            true
        } else {
            false
        }
    }

    /// An edit happened: the notice describes the past now. Returns whether one was shown.
    pub fn clear(&mut self) -> bool {
        self.generation += 1;
        self.current.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn undo(
        _: &mut crate::workspace::Workspace,
        _: &mut gpui::Window,
        _: &mut gpui::Context<crate::workspace::Workspace>,
    ) {
    }

    #[test]
    fn lifetimes_by_kind_and_action() {
        assert_eq!(Notice::info("Saved").lifetime(), INFO_TIME);
        assert_eq!(Notice::error("Cannot save").lifetime(), LONG_TIME);
        let with_undo = Notice::info("Move: removed 1 transition").with_action("Undo", undo);
        assert_eq!(with_undo.lifetime(), LONG_TIME);
        assert_eq!(with_undo.action.map(|a| a.label), Some("Undo"));
        assert_eq!(
            Notice::info("3 transitions were left out")
                .held(LONG_TIME)
                .lifetime(),
            LONG_TIME
        );
        assert_eq!(
            Notice::error("x").held(Duration::from_secs(1)).lifetime(),
            LONG_TIME,
            "a hold never shortens"
        );
    }

    #[test]
    fn a_notice_replaces_the_last_and_clears_once() {
        let mut n = Notices::default();
        assert!(n.current().is_none());
        let first = n.show(Notice::info("Saved Trip"));
        let second = n.show(Notice::error("Cannot open x"));
        assert_eq!(n.current().map(|c| c.text.as_ref()), Some("Cannot open x"));
        assert_eq!(n.number(), Some(second));
        // The first notice's timer fires late: the second stays.
        assert!(!n.expire(first));
        assert!(n.current().is_some());
        assert!(n.expire(second));
        assert!(n.current().is_none());
        assert!(!n.expire(second), "cleared once");
        assert_eq!(n.number(), None);

        // An edit clears it, and its timer then finds nothing to clear.
        let third = n.show(Notice::info("Split").with_action("Undo", undo));
        assert!(n.clear());
        assert!(!n.clear());
        assert!(!n.expire(third));
    }
}
