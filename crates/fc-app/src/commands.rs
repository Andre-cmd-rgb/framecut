//! Every user action: its GPUI action, label, default keys and handler.
//!
//! One table drives the key bindings, the command palette and button tooltips, so a shortcut
//! shown anywhere is always the one that works. Editing keys are bound in the `Editor` context,
//! which the command palette is not part of, so typing in the palette never edits.

use std::rc::Rc;

use gpui::{
    Action, App, Context, Div, InteractiveElement, KeyBinding, KeyBindingContextPredicate,
    Stateful, Window, actions,
};

use crate::workspace::Workspace;

pub type Run = fn(&mut Workspace, &mut Window, &mut Context<Workspace>);

/// A user action.
pub struct Command {
    pub label: &'static str,
    /// GPUI keystrokes; the first is shown in the palette and tooltips. `secondary` is Ctrl,
    /// or Cmd on macOS.
    pub keys: &'static [&'static str],
    pub context: &'static str,
    pub action: fn() -> Box<dyn Action>,
    pub run: Run,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Command({})", self.label)
    }
}

const WORKSPACE: &str = "Workspace";
/// Editing keys: in the editor, but not while a text field inside it has the keyboard.
const EDITOR: &str = "Editor && !TextInput";

macro_rules! commands {
    ($( $action:ident, $label:literal, [$($key:literal),*], $ctx:expr, $run:path; )*) => {
        actions!(framecut, [$($action),*]);

        /// All commands, in palette order.
        pub static COMMANDS: &[Command] = &[$(
            Command {
                label: $label,
                keys: &[$($key),*],
                context: $ctx,
                action: || Box::new($action),
                run: $run,
            },
        )*];

        /// Handlers for every action, attached to the workspace root.
        pub fn on_actions(div: Stateful<Div>, cx: &mut Context<Workspace>) -> Stateful<Div> {
            div $(.on_action(cx.listener(|this, _: &$action, window, cx| $run(this, window, cx))))*
        }

        /// The command for an action type, for tooltips.
        pub fn command_for<A: Action>() -> Option<&'static Command> {
            let name = <A as Action>::name_for_type();
            COMMANDS.iter().find(|c| (c.action)().name() == name)
        }
    };
}

commands! {
    TogglePalette, "Show all commands", ["secondary-shift-p"], WORKSPACE, Workspace::toggle_palette;
    ShowMediaPage, "Go to Media page", ["shift-2"], EDITOR, Workspace::show_media_page;
    ShowEditPage, "Go to Edit page", ["shift-4"], EDITOR, Workspace::show_edit_page;
    ShowColorPage, "Go to Color page", ["shift-6"], EDITOR, Workspace::show_color_page;
    ShowDeliverPage, "Go to Deliver page", ["shift-8"], EDITOR, Workspace::show_deliver_page;
    PlayPause, "Play / pause", ["space"], EDITOR, Workspace::play_pause;
    ShuttleReverse, "Shuttle backwards (J)", ["j"], EDITOR, Workspace::shuttle_reverse;
    ShuttleStop, "Stop (K)", ["k"], EDITOR, Workspace::shuttle_stop;
    ShuttleForward, "Shuttle forwards (L)", ["l"], EDITOR, Workspace::shuttle_forward;
    StepBack, "Step one frame back", ["left"], EDITOR, Workspace::step_back;
    StepForward, "Step one frame forward", ["right"], EDITOR, Workspace::step_forward;
    StepBackSecond, "Step one second back", ["shift-left"], EDITOR, Workspace::step_back_second;
    StepForwardSecond, "Step one second forward", ["shift-right"], EDITOR, Workspace::step_forward_second;
    PreviousEdit, "Go to previous edit", ["up"], EDITOR, Workspace::previous_edit;
    NextEdit, "Go to next edit", ["down"], EDITOR, Workspace::next_edit;
    GoToStart, "Go to start", ["home"], EDITOR, Workspace::go_to_start;
    GoToEnd, "Go to end", ["end"], EDITOR, Workspace::go_to_end;
    MarkIn, "Mark in", ["i"], EDITOR, Workspace::mark_in;
    MarkOut, "Mark out", ["o"], EDITOR, Workspace::mark_out;
    ClearMarks, "Clear in and out", ["alt-x"], EDITOR, Workspace::clear_marks;
    AppendToTimeline, "Append to timeline", ["e"], EDITOR, Workspace::append_to_timeline;
    InsertAtPlayhead, "Insert at playhead", ["f9"], EDITOR, Workspace::insert_at_playhead;
    OverwriteAtPlayhead, "Overwrite at playhead", ["f10"], EDITOR, Workspace::overwrite_at_playhead;
    SplitAtPlayhead, "Split at playhead", ["s"], EDITOR, Workspace::split_at_playhead;
    DeleteSelection, "Delete (leave gap)", ["delete", "backspace"], EDITOR, Workspace::delete_selection;
    RippleDelete, "Ripple delete", ["shift-delete", "shift-backspace"], EDITOR, Workspace::ripple_delete;
    Undo, "Undo", ["secondary-z"], EDITOR, Workspace::undo;
    Redo, "Redo", ["secondary-shift-z", "secondary-y"], EDITOR, Workspace::redo;
    SelectAll, "Select all clips", ["secondary-a"], EDITOR, Workspace::select_all;
    Deselect, "Deselect", ["escape"], EDITOR, Workspace::deselect;
    ZoomIn, "Zoom in", ["=", "secondary-="], EDITOR, Workspace::zoom_in;
    ZoomOut, "Zoom out", ["-", "secondary--"], EDITOR, Workspace::zoom_out;
    ZoomToFit, "Zoom to fit", ["shift-z"], EDITOR, Workspace::zoom_to_fit;
    ToggleSnapping, "Toggle snapping", ["n"], EDITOR, Workspace::toggle_snapping;
    ToggleLinkedSelection, "Toggle linked selection", ["secondary-shift-l"], EDITOR, Workspace::toggle_linked_selection;
    ToggleMediaBrowser, "Toggle media browser", ["secondary-b"], EDITOR, Workspace::toggle_media_browser;
    ToggleInspector, "Toggle inspector", ["secondary-alt-b"], EDITOR, Workspace::toggle_inspector;
    ToggleViewerSource, "Viewer: switch source / timeline", ["q"], EDITOR, Workspace::toggle_viewer_source;
    TogglePreviewQuality, "Toggle preview quality (proxy / original)", [], EDITOR, Workspace::toggle_preview_quality;
    ToggleGradeBypass, "Color: compare with ungraded (before / after)", ["shift-d"], EDITOR, Workspace::toggle_grade_bypass;
    ChooseLut, "Color: choose LUT…", [], EDITOR, Workspace::choose_lut;
    ResetGrade, "Color: reset grade", [], EDITOR, Workspace::reset_grade;
    ResetBalance, "Color: reset balance (exposure, temperature, tint)", [], EDITOR, Workspace::reset_balance;
    ResetLook, "Color: reset look (contrast, saturation)", [], EDITOR, Workspace::reset_look;
    NextExportPreset, "Deliver: next preset", [], EDITOR, Workspace::next_export_preset;
    ToggleWaitForPower, "Deliver: wait until plugged in (on / off)", [], EDITOR, Workspace::toggle_wait_for_power;
    ImportFiles, "Import files…", ["secondary-i"], EDITOR, Workspace::import_files;
    ImportFolder, "Import folder…", ["secondary-shift-i"], EDITOR, Workspace::import_folder;
    CancelImports, "Media: stop importing", [], EDITOR, Workspace::cancel_imports;
    ChooseInputProfile, "Media: input profile…", [], EDITOR, Workspace::choose_input_profile;
    RelinkMedia, "Media: relink…", [], EDITOR, Workspace::relink_media;
    LookAgainForMedia, "Media: look for missing files again", [], EDITOR, Workspace::look_again_for_media;
    ShowMediaInFolder, "Media: show in folder", [], EDITOR, Workspace::show_media_in_folder;
    RemoveMedia, "Media: remove from project", [], EDITOR, Workspace::remove_media;
    RateFps23976, "Timeline: 23.976 fps", [], EDITOR, Workspace::choose_rate_at::<0>;
    RateFps24, "Timeline: 24 fps", [], EDITOR, Workspace::choose_rate_at::<1>;
    RateFps25, "Timeline: 25 fps", [], EDITOR, Workspace::choose_rate_at::<2>;
    RateFps2997, "Timeline: 29.97 fps", [], EDITOR, Workspace::choose_rate_at::<3>;
    RateFps30, "Timeline: 30 fps", [], EDITOR, Workspace::choose_rate_at::<4>;
    RateFps50, "Timeline: 50 fps", [], EDITOR, Workspace::choose_rate_at::<5>;
    RateFps5994, "Timeline: 59.94 fps", [], EDITOR, Workspace::choose_rate_at::<6>;
    RateFps60, "Timeline: 60 fps", [], EDITOR, Workspace::choose_rate_at::<7>;
    NewProject, "New project", ["secondary-n"], WORKSPACE, Workspace::new_project;
    OpenProject, "Open project…", ["secondary-o"], WORKSPACE, Workspace::open_project;
    SaveProject, "Save project", ["secondary-s"], WORKSPACE, Workspace::save_project;
    SaveProjectAs, "Save project as…", ["secondary-shift-s"], WORKSPACE, Workspace::save_project_as;
    RestoreRecovery, "Recovery: restore autosaved copy", [], WORKSPACE, Workspace::restore_recovery;
    DiscardRecovery, "Recovery: discard autosaved copy", [], WORKSPACE, Workspace::discard_recovery;
    ShowRecoveries, "Recovery: show autosaved copies", [], WORKSPACE, Workspace::show_recoveries;
    SaveDiagnosticReport, "Help: Save diagnostic report…", [], WORKSPACE, Workspace::open_report_dialog;
    ToggleCrashDumps, "Help: Write crash dumps (on / off)", [], WORKSPACE, Workspace::toggle_crash_dumps;
    Quit, "Quit Framecut", ["secondary-q"], WORKSPACE, Workspace::quit;
}

/// The commands that choose the timeline's frame rate, in [`crate::append::rates`]' order.
pub fn rate_commands() -> [Option<&'static Command>; 8] {
    [
        command_for::<RateFps23976>(),
        command_for::<RateFps24>(),
        command_for::<RateFps25>(),
        command_for::<RateFps2997>(),
        command_for::<RateFps30>(),
        command_for::<RateFps50>(),
        command_for::<RateFps5994>(),
        command_for::<RateFps60>(),
    ]
}

/// Key bindings for every command, with `secondary` resolved for the host OS.
pub fn key_bindings(cx: &App) -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    for cmd in COMMANDS {
        let predicate =
            Rc::new(KeyBindingContextPredicate::parse(cmd.context).expect("valid key context"));
        for key in cmd.keys {
            match KeyBinding::load(
                key,
                (cmd.action)(),
                Some(Rc::clone(&predicate)),
                false,
                None,
                cx,
            ) {
                Ok(b) => bindings.push(b),
                Err(e) => log::error!("cannot bind {key:?} to {}: {e}", cmd.label),
            }
        }
    }
    bindings
}

/// Shortcut text for display: `Ctrl+Shift+P`, or `⌘⇧P` on macOS.
pub fn display_keys(keys: &str, mac: bool) -> String {
    keys.split_whitespace()
        .map(|k| display_keystroke(k, mac))
        .collect::<Vec<_>>()
        .join(" ")
}

fn display_keystroke(stroke: &str, mac: bool) -> String {
    let (mods, key) = if stroke == "-" {
        ("", "-")
    } else if let Some(m) = stroke.strip_suffix("--") {
        (m, "-")
    } else {
        stroke.rsplit_once('-').unwrap_or(("", stroke))
    };
    let mut parts: Vec<String> = Vec::new();
    for m in mods.split('-').filter(|m| !m.is_empty()) {
        let label = match (m, mac) {
            ("secondary" | "cmd", true) => "⌘",
            ("secondary" | "ctrl", false) => "Ctrl",
            ("ctrl", true) => "⌃",
            ("cmd", false) => "Win",
            ("shift", true) => "⇧",
            ("shift", false) => "Shift",
            ("alt", true) => "⌥",
            ("alt", false) => "Alt",
            (other, _) => other,
        };
        parts.push(label.to_string());
    }
    let key = match key {
        "space" => "Space".to_string(),
        "left" => "←".to_string(),
        "right" => "→".to_string(),
        "up" => "↑".to_string(),
        "down" => "↓".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "delete" => "Del".to_string(),
        "backspace" => if mac { "⌫" } else { "Backspace" }.to_string(),
        "escape" => "Esc".to_string(),
        "enter" => "Enter".to_string(),
        k if k.chars().count() == 1 => k.to_uppercase(),
        k => {
            let mut c = k.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
    };
    parts.push(key);
    if mac { parts.concat() } else { parts.join("+") }
}

/// The first shortcut of `cmd` for display, if it has one.
pub fn shortcut(cmd: &Command, mac: bool) -> Option<String> {
    cmd.keys.first().map(|k| display_keys(k, mac))
}

/// Case-insensitive fuzzy match: every query character appears in order. Lower is better;
/// `None` is no match. Word starts and consecutive runs score better.
pub fn fuzzy_score(label: &str, query: &str) -> Option<u32> {
    let query: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if query.is_empty() {
        return Some(0);
    }
    let label: Vec<char> = label.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0u32;
    let mut qi = 0;
    let mut last: Option<usize> = None;
    for (i, &c) in label.iter().enumerate() {
        if qi < query.len() && c == query[qi] {
            let word_start = i == 0 || !label[i - 1].is_alphanumeric();
            score += match last {
                Some(l) if l + 1 == i => 0,
                _ if word_start => 1,
                _ => 3,
            };
            last = Some(i);
            qi += 1;
        }
    }
    (qi == query.len()).then_some(score + label.len() as u32 / 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystroke_display() {
        assert_eq!(display_keys("secondary-shift-p", false), "Ctrl+Shift+P");
        assert_eq!(display_keys("secondary-shift-p", true), "⌘⇧P");
        assert_eq!(display_keys("shift-delete", false), "Shift+Del");
        assert_eq!(display_keys("space", false), "Space");
        assert_eq!(display_keys("-", false), "-");
        assert_eq!(display_keys("secondary--", false), "Ctrl+-");
        assert_eq!(display_keys("=", false), "=");
        assert_eq!(display_keys("left", false), "←");
        assert_eq!(display_keys("alt-x", true), "⌥X");
        assert_eq!(display_keys("shift-2", false), "Shift+2");
    }

    #[test]
    fn commands_are_unique_and_labelled() {
        for (i, c) in COMMANDS.iter().enumerate() {
            assert!(!c.label.is_empty());
            for other in &COMMANDS[..i] {
                assert_ne!(c.label, other.label);
                assert_ne!((c.action)().name(), (other.action)().name());
                for k in c.keys {
                    assert!(
                        !other.keys.contains(k) || other.context != c.context,
                        "{k} is bound twice"
                    );
                }
            }
        }
        assert_eq!(
            command_for::<SplitAtPlayhead>().map(|c| c.label),
            Some("Split at playhead")
        );
    }

    /// The rate commands say the rate they choose.
    #[test]
    fn rate_commands_follow_the_rates() {
        for (command, rate) in rate_commands().into_iter().zip(crate::append::rates()) {
            let label = format!("Timeline: {}", crate::timecode::rate_label(rate));
            assert_eq!(command.map(|c| c.label), Some(label.as_str()));
        }
    }

    /// Editing keys work in the editor but not while a text field inside it has the keyboard,
    /// so typing a title never splits or deletes clips. Workspace keys (save, palette) work in
    /// both.
    #[test]
    fn typing_in_a_field_never_reaches_editing_keys() {
        use gpui::KeyContext;
        let stack = |names: &[&str]| -> Vec<KeyContext> {
            names
                .iter()
                .map(|n| KeyContext::parse(n).unwrap())
                .collect()
        };
        // As GPUI matches a binding: at some depth of the focused element's context stack.
        let matches = |predicate: &str, contexts: &[KeyContext]| {
            let p = KeyBindingContextPredicate::parse(predicate).unwrap();
            (1..=contexts.len()).any(|d| p.eval_inner(&contexts[..d], contexts))
        };
        let editor = stack(&["Workspace", "Editor"]);
        let field = stack(&["Workspace", "Editor", "TextInput"]);
        let value = stack(&["Workspace", "Editor", "ValueField"]);
        let palette = stack(&["Workspace", "Palette"]);
        assert!(matches(EDITOR, &editor));
        assert!(!matches(EDITOR, &field));
        assert!(
            matches(EDITOR, &value),
            "a focused value box still plays and steps"
        );
        assert!(!matches(EDITOR, &palette));
        assert!(matches(WORKSPACE, &field));
        assert!(matches(crate::ui::text_input::CONTEXT, &field));
    }

    #[test]
    fn fuzzy() {
        assert!(fuzzy_score("Split at playhead", "split").is_some());
        assert!(fuzzy_score("Split at playhead", "sap").is_some());
        assert!(fuzzy_score("Split at playhead", "xyz").is_none());
        let a = fuzzy_score("Toggle snapping", "sn").unwrap();
        let b = fuzzy_score("Show all commands", "sn").unwrap();
        assert!(a < b, "{a} {b}");
        assert_eq!(fuzzy_score("Anything", ""), Some(0));
    }
}
