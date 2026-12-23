//! Problems that stay on screen until they are solved or the user hides them: autosave
//! failing (the user's changes are then only in memory), missing source files and LUTs, no video
//! or no sound (`devices.rs`), sound with gaps (`late_sound.rs`) and, at startup, an earlier session that ended in a crash. Unlike
//! the status bar's notice, which a later message or an edit
//! replaces, an alert stays. Each shows as one line under the top bar (`ui/alert_bar.rs`).

/// What an alert is about. At most one alert of each kind shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    /// Autosave couldn't write its recovery copy. Cleared by the next autosave or save that
    /// works.
    AutosaveFailed,
    /// An earlier session ended without a clean quit (a crash, a forced quit, a power loss).
    /// Shown at startup until the user saves a diagnostic report or dismisses it.
    PreviousCrash,
    /// Source files of the project are missing, can't be read or were replaced. Cleared when
    /// each was relinked or is there again.
    MissingMedia,
    /// A grade's LUT file is missing or can't be used. Cleared when it was chosen again.
    MissingLut,
    /// The viewer can't show video. Cleared when it does (`devices.rs`).
    NoVideo,
    /// No sound output works. Cleared when one does (`devices.rs`).
    NoSound,
    /// A file is read too slowly for its sound. Cleared when sound has played without gaps for
    /// a while (`late_sound.rs`).
    LateSound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub kind: AlertKind,
    /// One line; the bar cuts it to fit and shows the whole in a tooltip.
    pub text: String,
}

/// The alerts on screen, oldest first.
#[derive(Debug, Default)]
pub struct Alerts {
    items: Vec<Alert>,
    /// Kinds the user hid: not shown again until the problem was solved once.
    hidden: Vec<AlertKind>,
}

impl Alerts {
    pub fn items(&self) -> &[Alert] {
        &self.items
    }

    /// Shows `text` for `kind`, in place of the alert of that kind before. Returns whether
    /// anything on screen changed. A kind the user hid stays hidden.
    pub fn set(&mut self, kind: AlertKind, text: impl Into<String>) -> bool {
        if self.hidden.contains(&kind) {
            return false;
        }
        let alert = Alert {
            kind,
            text: text.into(),
        };
        match self.items.iter_mut().find(|a| a.kind == kind) {
            Some(a) if *a == alert => false,
            Some(a) => {
                *a = alert;
                true
            }
            None => {
                self.items.push(alert);
                true
            }
        }
    }

    /// The problem of `kind` is solved: its alert goes, and a new one will show again.
    /// Returns whether anything on screen changed.
    pub fn clear(&mut self, kind: AlertKind) -> bool {
        self.hidden.retain(|k| *k != kind);
        let before = self.items.len();
        self.items.retain(|a| a.kind != kind);
        self.items.len() != before
    }

    /// The user hid the alert of `kind`: it doesn't come back until the problem was solved
    /// once ([`Alerts::clear`]).
    pub fn hide(&mut self, kind: AlertKind) -> bool {
        if !self.hidden.contains(&kind) {
            self.hidden.push(kind);
        }
        let before = self.items.len();
        self.items.retain(|a| a.kind != kind);
        self.items.len() != before
    }
}

/// What the alert says when autosave failed with `reason`.
pub fn autosave_failed_text(reason: &str) -> String {
    format!(
        "Autosave failed, so your latest changes are only in memory. Save the project to keep \
         them. ({reason})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alerts_stay_until_solved_or_hidden() {
        let mut a = Alerts::default();
        assert!(a.items().is_empty());
        assert!(a.set(AlertKind::AutosaveFailed, "disk full"));
        assert!(
            !a.set(AlertKind::AutosaveFailed, "disk full"),
            "nothing new"
        );
        assert!(
            a.set(AlertKind::AutosaveFailed, "access denied"),
            "one per kind"
        );
        assert_eq!(a.items().len(), 1);
        assert_eq!(a.items()[0].text, "access denied");
        // Hidden: later failures don't bring it back...
        assert!(a.hide(AlertKind::AutosaveFailed));
        assert!(!a.set(AlertKind::AutosaveFailed, "still failing"));
        assert!(a.items().is_empty());
        // ...until an autosave worked once.
        assert!(!a.clear(AlertKind::AutosaveFailed));
        assert!(a.set(AlertKind::AutosaveFailed, "failing again"));
        assert!(a.clear(AlertKind::AutosaveFailed));
        assert!(a.items().is_empty());
        let text = autosave_failed_text("can't create the folder");
        assert!(text.starts_with("Autosave failed") && text.ends_with("(can't create the folder)"));
    }
}
