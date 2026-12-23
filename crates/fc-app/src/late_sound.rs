//! Tells the user when files are read too slowly for their sound (`fc_playback::LateSound`),
//! so that gaps aren't taken for a fault in the recording. The alert stays until sound has
//! played without gaps for a while, the project is closed or the user hides it.

use std::path::Path;

use fc_playback::LateSound;
use gpui::Context;

use crate::alerts::{AlertKind, Alerts};
use crate::imports::display_name;
use crate::workspace::Workspace;

fn gaps_text(file: &Path) -> String {
    format!(
        "The sound has gaps: \u{201c}{}\u{201d} can't be read fast enough. Its drive may be slow \
         or busy. If this goes on, move the file to a faster drive. Exports keep all their sound.",
        display_name(file)
    )
}

fn given_up_text(file: &Path) -> String {
    format!(
        "Playing without sound: \u{201c}{}\u{201d} can't be read fast enough. Its drive may be \
         slow or busy. Pause and play to try again. Exports keep all their sound.",
        display_name(file)
    )
}

/// Shows, changes or clears the alert. Whether anything on screen changed.
fn tell(alerts: &mut Alerts, news: &LateSound) -> bool {
    match news {
        LateSound::Gaps(file) => alerts.set(AlertKind::LateSound, gaps_text(file)),
        LateSound::GivenUp(file) => alerts.set(AlertKind::LateSound, given_up_text(file)),
        LateSound::Over => alerts.clear(AlertKind::LateSound),
    }
}

impl Workspace {
    pub(crate) fn late_sound(&mut self, news: &LateSound, cx: &mut Context<Self>) {
        if tell(&mut self.alerts, news) {
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alert_names_the_file_and_stays_until_the_sound_is_fine() {
        let mut alerts = Alerts::default();
        let file = Path::new("card/talk.mov");
        assert!(tell(&mut alerts, &LateSound::Gaps(file.into())));
        let text = |a: &Alerts| a.items()[0].text.clone();
        assert!(text(&alerts).starts_with("The sound has gaps: \u{201c}talk.mov\u{201d}"));
        assert!(tell(&mut alerts, &LateSound::GivenUp(file.into())));
        assert_eq!(alerts.items().len(), 1);
        assert!(text(&alerts).starts_with("Playing without sound: \u{201c}talk.mov\u{201d}"));
        assert!(tell(&mut alerts, &LateSound::Over));
        assert!(alerts.items().is_empty());
        // Hidden, it stays away for the rest of the episode.
        tell(&mut alerts, &LateSound::Gaps(file.into()));
        alerts.hide(AlertKind::LateSound);
        assert!(!tell(&mut alerts, &LateSound::GivenUp(file.into())));
        tell(&mut alerts, &LateSound::Over);
        assert!(tell(&mut alerts, &LateSound::Gaps(file.into())));
    }
}
