//! The Toolbox: what goes on the timeline without a file. Transitions, titles and solid colors,
//! as a list in place of the media browser's clips (`ui/toolbox.rs`), each added by its command
//! or dragged onto the timeline (`ui/timeline/tool_drag.rs`).

use fc_timeline::TransitionKind;
use fc_titles::Template;
use gpui::{App, FocusHandle, ScrollHandle};

use crate::commands::{self, Command, command_for};
use crate::icons::Icon;
use crate::titles::{Graphic, template_label};
use crate::transitions::kind_name;

/// One row of the Toolbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    CrossDissolve,
    DipToBlack,
    DipToWhite,
    Title,
    LowerThird,
    PlaceAndDate,
    SolidColor,
}

/// What a tool puts on the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Makes {
    /// Goes on a cut.
    Transition(TransitionKind),
    /// Goes on a video track.
    Graphic(Graphic),
}

/// The list, under the titles of its groups.
pub const GROUPS: [(&str, &[Tool]); 3] = [
    (
        "Transitions",
        &[Tool::CrossDissolve, Tool::DipToBlack, Tool::DipToWhite],
    ),
    (
        "Titles",
        &[Tool::Title, Tool::LowerThird, Tool::PlaceAndDate],
    ),
    ("Generators", &[Tool::SolidColor]),
];

impl Tool {
    /// Every tool in the order of the list.
    pub fn all() -> impl DoubleEndedIterator<Item = Tool> + Clone {
        GROUPS.iter().flat_map(|(_, tools)| tools.iter().copied())
    }

    pub fn makes(self) -> Makes {
        let title = |template| Makes::Graphic(Graphic::Title(template));
        match self {
            Tool::CrossDissolve => Makes::Transition(TransitionKind::CrossDissolve),
            Tool::DipToBlack => Makes::Transition(TransitionKind::DipToBlack),
            Tool::DipToWhite => Makes::Transition(TransitionKind::DipToWhite),
            Tool::Title => title(Template::CenteredTitle),
            Tool::LowerThird => title(Template::LowerThird),
            Tool::PlaceAndDate => title(Template::PlaceAndDate),
            Tool::SolidColor => Makes::Graphic(Graphic::SolidColor),
        }
    }

    /// Called as on the timeline and in the inspector.
    pub fn label(self) -> &'static str {
        match self.makes() {
            Makes::Transition(kind) => kind_name(&kind),
            Makes::Graphic(Graphic::Title(template)) => template_label(&template),
            Makes::Graphic(Graphic::SolidColor) => "Solid color",
        }
    }

    pub fn icon(self) -> Icon {
        match self {
            Tool::CrossDissolve => Icon::Transition,
            Tool::DipToBlack => Icon::DipToBlack,
            Tool::DipToWhite => Icon::DipToWhite,
            Tool::Title | Tool::LowerThird | Tool::PlaceAndDate => Icon::TitleT,
            Tool::SolidColor => Icon::SolidColor,
        }
    }

    /// The command that adds it without the mouse, where the selection and the playhead say.
    pub fn command(self) -> Option<&'static Command> {
        match self {
            Tool::CrossDissolve => command_for::<commands::AddCrossDissolve>(),
            Tool::DipToBlack => command_for::<commands::AddDipToBlack>(),
            Tool::DipToWhite => command_for::<commands::AddDipToWhite>(),
            Tool::Title => command_for::<commands::AddTitle>(),
            Tool::LowerThird => command_for::<commands::AddLowerThird>(),
            Tool::PlaceAndDate => command_for::<commands::AddPlaceAndDate>(),
            Tool::SolidColor => command_for::<commands::AddSolidColor>(),
        }
    }

    /// The tool `steps` further down the list. It ends at both ends.
    pub fn beside(self, steps: isize) -> Tool {
        let at = Tool::all().position(|t| t == self).unwrap_or(0);
        let last = Tool::all().count() - 1;
        let to = at.saturating_add_signed(steps).min(last);
        Tool::all().nth(to).unwrap_or(self)
    }
}

/// The Toolbox as the media browser shows it. It is not saved: the app starts with the clips.
#[derive(Debug)]
pub struct Toolbox {
    /// Shown in place of the clips on the Edit page.
    pub open: bool,
    /// The row the keyboard is on while the list has it.
    pub row: Tool,
    pub focus: FocusHandle,
    pub scroll: ScrollHandle,
}

impl Toolbox {
    pub fn new(cx: &App) -> Toolbox {
        Toolbox {
            open: false,
            row: Tool::CrossDissolve,
            focus: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_is_listed_once_with_its_own_command() {
        let tools: Vec<Tool> = Tool::all().collect();
        let mut commands: Vec<&str> = tools
            .iter()
            .map(|t| t.command().expect("a command").label)
            .collect();
        assert_eq!(commands.len(), 7);
        commands.sort_unstable();
        commands.dedup();
        assert_eq!(commands.len(), 7);
        for tool in tools {
            // `Transition: add cross-dissolve` is the row `Cross-dissolve`.
            let (label, command) = (tool.label(), tool.command().unwrap().label);
            assert!(
                command.to_lowercase().ends_with(&label.to_lowercase()),
                "{label}: {command}"
            );
        }
    }

    #[test]
    fn arrows_go_through_the_groups_and_stay_in_the_list() {
        assert_eq!(Tool::CrossDissolve.beside(1), Tool::DipToBlack);
        assert_eq!(Tool::DipToWhite.beside(1), Tool::Title);
        assert_eq!(Tool::Title.beside(-1), Tool::DipToWhite);
        assert_eq!(Tool::CrossDissolve.beside(-1), Tool::CrossDissolve);
        assert_eq!(Tool::SolidColor.beside(1), Tool::SolidColor);
        assert_eq!(Tool::Title.beside(isize::MIN), Tool::CrossDissolve);
        assert_eq!(Tool::Title.beside(isize::MAX), Tool::SolidColor);
    }
}
