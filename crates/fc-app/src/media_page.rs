//! What the timeline's commands do on the Media page, which doesn't show the timeline.
//!
//! The keys that select all and delete are about the clips on this page: `Ctrl+A` and `Del`
//! there must never empty the film out of sight. The other commands that change the timeline's
//! clips and tracks do nothing but say where it is. Placing clips from the browser works on both,
//! and adding a title or a color goes to the Edit page itself.

use gpui::{Action, Context, Window};

use crate::commands::{self, Run};
use crate::notice::Notice;
use crate::workspace::{Page, Workspace};

macro_rules! is_one_of {
    ($name:ident, $($action:ident)*) => {
        [$(<commands::$action as Action>::name_for_type()),*].contains(&$name)
    };
}

/// What the command `name` does on the Media page, where that isn't what it does elsewhere.
fn on_media_page(name: &str) -> Option<Run> {
    if is_one_of!(name, SelectAll) {
        return Some(Workspace::select_all_media);
    }
    if is_one_of!(name, DeleteSelection RippleDelete) {
        return Some(Workspace::remove_media);
    }
    let of_the_timeline = is_one_of!(name,
        SplitAtPlayhead SelectMode TrimMode SelectNearestEditPoint SwitchEditSide
        NudgeLeft NudgeRight NudgeLeftMany NudgeRightMany
        TrimStartToPlayhead TrimEndToPlayhead RippleStartToPlayhead RippleEndToPlayhead
        AddCrossDissolve AddDipToBlack AddDipToWhite
        CenterTransition EndTransitionAtCut StartTransitionAtCut RemoveTransition
        RefillTitle
        GainUp GainDown FadeInToPlayhead FadeOutFromPlayhead RemoveFades ResetOpacity ResetGain
        CopyClips CutClips PasteClips PasteInsert DuplicateClips
        FocusTrackAbove FocusTrackBelow RenameTrack AddVideoTrack AddAudioTrack
        DeleteTrack DeleteEmptyTracks ToggleTrackLock ToggleTrackMute ToggleTrackSolo
        ChooseLut CopyGrade PasteGrade ResetGrade ResetBalance ResetLook
    );
    of_the_timeline.then_some(Workspace::say_where_the_timeline_is)
}

/// The same for one chosen in the palette. Its label says what it does, and "Ripple delete" says
/// nothing of the media its key removes there; "Media: remove from project" does.
fn chosen_on_media_page(name: &str) -> Option<Run> {
    if is_one_of!(name, DeleteSelection RippleDelete) {
        return Some(Workspace::say_where_the_timeline_is);
    }
    on_media_page(name)
}

impl Workspace {
    /// What the command `name`, which does `run`, does on this page. Nothing when its held key
    /// repeats a command that runs once.
    pub(crate) fn on_this_page(&self, name: &str, run: Run) -> Run {
        if self.held_keys.ignores_repeat(name) {
            return |_, _, _| {};
        }
        match self.page {
            Page::Media => on_media_page(name).unwrap_or(run),
            _ => run,
        }
    }

    /// The same for a command chosen by its label.
    pub(crate) fn chosen_on_this_page(&self, name: &str, run: Run) -> Run {
        match self.page {
            Page::Media => chosen_on_media_page(name).unwrap_or(run),
            _ => run,
        }
    }

    fn say_where_the_timeline_is(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let notice = Notice::info("The timeline is on the Edit page")
            .with_action("Go there", Workspace::show_edit_page);
        self.show_notice(notice, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn does(name: &str) -> Option<usize> {
        on_media_page(name).map(|run| run as usize)
    }

    /// `Ctrl+A` and `Del` on the Media page emptied the timeline, which isn't shown there.
    #[test]
    fn selecting_all_and_deleting_are_about_the_media_there() {
        let all = Workspace::select_all_media as Run as usize;
        let remove = Workspace::remove_media as Run as usize;
        assert_eq!(does(commands::SelectAll::name_for_type()), Some(all));
        assert_eq!(
            does(commands::DeleteSelection::name_for_type()),
            Some(remove)
        );
        assert_eq!(does(commands::RippleDelete::name_for_type()), Some(remove));
    }

    /// "Ripple delete" chosen in the palette there removed the media selected in the browser.
    #[test]
    fn deleting_by_its_label_is_about_the_timeline() {
        let chosen = |name| chosen_on_media_page(name).map(|run| run as usize);
        let says = Workspace::say_where_the_timeline_is as Run as usize;
        let all = Workspace::select_all_media as Run as usize;
        assert_eq!(
            chosen(commands::DeleteSelection::name_for_type()),
            Some(says)
        );
        assert_eq!(chosen(commands::RippleDelete::name_for_type()), Some(says));
        assert_eq!(chosen(commands::RemoveMedia::name_for_type()), None);
        assert_eq!(chosen(commands::SelectAll::name_for_type()), Some(all));
    }

    #[test]
    fn what_changes_clips_out_of_sight_says_where_the_timeline_is() {
        let says = Workspace::say_where_the_timeline_is as Run as usize;
        for name in [
            commands::SplitAtPlayhead::name_for_type(),
            commands::NudgeLeft::name_for_type(),
            commands::CutClips::name_for_type(),
            commands::PasteGrade::name_for_type(),
            commands::RenameTrack::name_for_type(),
        ] {
            assert_eq!(does(name), Some(says), "{name}");
        }
        // What the page itself is for works as ever.
        for name in [
            commands::AppendToTimeline::name_for_type(),
            commands::AddTitle::name_for_type(),
            commands::PlayPause::name_for_type(),
            commands::MarkIn::name_for_type(),
            commands::Undo::name_for_type(),
            commands::ShowEditPage::name_for_type(),
        ] {
            assert_eq!(does(name), None, "{name}");
        }
    }
}
