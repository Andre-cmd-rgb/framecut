//! The keyboard on controls: Tab and Shift+Tab move over every button, Enter or Space presses
//! the one with the focus ring, Esc goes back to editing. Editing keys keep working while a
//! button in the editor has the keyboard, except the ones that press it.
//!
//! The mouse never moves the keyboard to a button: a click on Split leaves Space playing.
//! While a dialog is open, Tab stays inside it.
//!
//! A control that takes the keyboard where it can't be seen is scrolled into view: it is asked
//! where it is ([`ShowControl`]), and the scrolling panels around it move just enough.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use gpui::{
    Action, App, Bounds, BoxShadow, Context, Div, FocusHandle, Hsla, KeyBinding, KeyDownEvent,
    Keystroke, NoAction, Pixels, Role, ScrollHandle, SharedString, Stateful, Window, actions,
    canvas, point, prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::icons::Icon;
use crate::ui::command_tooltip;
use crate::ui::text_input::SelectAll;
use crate::workspace::Workspace;

actions!(
    controls,
    [
        NextControl,
        PreviousControl,
        LeaveControl,
        PreviousInRow,
        NextInRow,
        FirstInRow,
        LastInRow
    ]
);

/// The key context of a control, deeper than the `Editor` or the dialog it is in.
pub const CONTEXT: &str = "Control";
/// The key context of a row with one current item (tabs, shots), besides that of a control. It
/// is one stop for Tab, on the current item: arrows move to another.
pub const ROW: &str = "Row";
const RING: f32 = 2.0;
/// Kept free around a control scrolled into view, so it is seen that the panel goes on.
const VIEW_MARGIN: f32 = 12.0;

/// Tab order everywhere, and the keys a focused control takes from the editor: without these,
/// Space would play and Enter would run whatever command it is bound to.
pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("tab", NextControl, Some("Workspace")),
        KeyBinding::new("shift-tab", PreviousControl, Some("Workspace")),
        KeyBinding::new("escape", LeaveControl, Some(CONTEXT)),
        KeyBinding::new("enter", NoAction, Some(CONTEXT)),
        KeyBinding::new("space", NoAction, Some(CONTEXT)),
        KeyBinding::new("left", PreviousInRow, Some(ROW)),
        KeyBinding::new("right", NextInRow, Some(ROW)),
        KeyBinding::new("home", FirstInRow, Some(ROW)),
        KeyBinding::new("end", LastInRow, Some(ROW)),
    ]
}

/// Asks the control with the keyboard where it is in the window, then every scrolling panel
/// around it to bring that into view.
#[derive(Debug, Clone, Default, Action)]
#[action(no_json, no_register)]
pub struct ShowControl(Arc<Mutex<Option<Bounds<Pixels>>>>);

impl PartialEq for ShowControl {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl ShowControl {
    pub fn answer(&self, at: Bounds<Pixels>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(at);
    }

    fn at(&self) -> Option<Bounds<Pixels>> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Scrolls the control that just took the keyboard into view.
pub fn show_focused(window: &mut Window, cx: &mut App) {
    window.dispatch_action(Box::new(ShowControl::default()), cx);
}

/// The same after a change to what has the keyboard, once that is drawn.
pub fn show_focused_next(window: &Window) {
    window.on_next_frame(|window, _| window.on_next_frame(show_focused));
}

/// How far a panel showing `view` (start and length) moves its content so that `item` is in
/// it, as little as that takes. An item too long for it shows its start.
fn reveal(view: (f32, f32), item: (f32, f32)) -> f32 {
    let (start, end) = (item.0 - VIEW_MARGIN, item.0 + item.1 + VIEW_MARGIN);
    if start < view.0 || end - start > view.1 {
        view.0 - start
    } else {
        (view.0 + view.1 - end).min(0.0)
    }
}

/// The offset at which a panel shows `item`, which it drew where it is at the offset `drawn`,
/// and how far that moves it. Offsets go from 0 down to `-most`.
pub fn scrolled(view: (f32, f32), item: (f32, f32), drawn: f32, most: f32) -> (f32, f32) {
    let within = |offset: f32| offset.max(-most).min(0.0);
    // The panel drew itself within its limits, whatever it was told.
    let drawn = within(drawn);
    let to = within(drawn + reveal(view, item));
    (to, to - drawn)
}

/// A panel that scrolls.
pub trait Scrolls: Sized {
    /// Follows `scroll`, which moves when a control inside takes the keyboard out of view.
    fn scrolls_to_controls(self, scroll: &ScrollHandle) -> Self;
}

impl Scrolls for Stateful<Div> {
    fn scrolls_to_controls(self, scroll: &ScrollHandle) -> Self {
        let handle = scroll.clone();
        // The controls say where they were drawn, which was at this offset: asked twice before
        // the next frame, the panel must not go twice as far.
        let drawn = scroll.offset();
        self.track_scroll(scroll)
            .on_action(move |show: &ShowControl, window, cx| {
                // Panels around this one look for it too.
                cx.propagate();
                let Some(item) = show.at() else {
                    return;
                };
                let (view, most) = (handle.bounds(), handle.max_offset());
                let axis = |view: (Pixels, Pixels), item: (Pixels, Pixels), at: Pixels, most| {
                    let f = |(start, len): (Pixels, Pixels)| (f32::from(start), f32::from(len));
                    let (to, moved) = scrolled(f(view), f(item), f32::from(at), f32::from(most));
                    (px(to), px(moved))
                };
                let (x, moved_x) = axis(
                    (view.left(), view.size.width),
                    (item.left(), item.size.width),
                    drawn.x,
                    most.x,
                );
                let (y, moved_y) = axis(
                    (view.top(), view.size.height),
                    (item.top(), item.size.height),
                    drawn.y,
                    most.y,
                );
                show.answer(Bounds::new(
                    item.origin + point(moved_x, moved_y),
                    item.size,
                ));
                if point(x, y) != handle.offset() {
                    handle.set_offset(point(x, y));
                    window.refresh();
                }
            })
    }
}

/// The keys that press a focused control, as GPUI has them.
fn presses(k: &Keystroke) -> bool {
    matches!(k.key.as_str(), "enter" | "space") && !k.modifiers.modified()
}

/// Something to press, for the keyboard and for screen readers.
pub trait Control: Sized {
    /// Makes this a stop for Tab, with `name` for screen readers and a ring in the color
    /// `ring` while the keyboard is on it. Call it after `id`; the click handler is the
    /// caller's and serves mouse and keyboard.
    fn control(self, role: Role, name: impl Into<SharedString>, ring: Hsla) -> Self;

    /// Tooltip, name and shortcut from the command this button runs.
    fn runs<A: Action>(self, mac: bool) -> Self;
}

impl Control for Stateful<Div> {
    fn control(self, role: Role, name: impl Into<SharedString>, ring: Hsla) -> Self {
        // Drawn inside the control, so it moves nothing and no neighbor or panel cuts it off.
        let ring = BoxShadow::new(px(0.), px(0.), ring)
            .spread_radius(px(RING))
            .inset();
        // Where it was last drawn, for `ShowControl`.
        let drawn = Rc::new(Cell::new(Bounds::default()));
        let here = Rc::clone(&drawn);
        self.child(
            canvas(move |b, _, _| drawn.set(b), |_, _, _, _| {})
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
        )
        .on_action(move |show: &ShowControl, _, cx| {
            show.answer(here.get());
            cx.propagate();
        })
        .tab_index(0)
        .key_context(CONTEXT)
        .role(role)
        .aria_label(name)
        .focus_visible(move |s| s.shadow(vec![ring]))
        .on_any_mouse_down(|_, window, _| window.prevent_default())
        // A dialog around this has its own meaning for Enter.
        .on_key_down(|e: &KeyDownEvent, _, cx| {
            if presses(&e.keystroke) {
                cx.stop_propagation();
            }
        })
    }

    fn runs<A: Action>(self, mac: bool) -> Self {
        let cmd = command_for::<A>();
        self.when_some(cmd, |d, c| {
            d.aria_label(c.label)
                .when_some(commands::shortcut(c, mac), |d, k| d.aria_keyshortcuts(k))
        })
        .tooltip(command_tooltip(cmd, mac))
    }
}

/// What an icon button is called when nothing says more: the icon's meaning, or its file name
/// (`zoom-in`: "Zoom in").
pub fn icon_name(icon: Icon) -> SharedString {
    let name = match icon {
        Icon::GoStart => "Go to start",
        Icon::GoEnd => "Go to end",
        Icon::Append => "Append to timeline",
        Icon::Trash => "Delete",
        Icon::Ripple => "Ripple delete",
        Icon::Magnet => "Snapping",
        Icon::Link => "Linked selection",
        Icon::Fit => "Zoom to fit",
        Icon::Eye => "Hide track",
        Icon::EyeOff => "Show track",
        Icon::Speaker => "Mute track",
        Icon::SpeakerOff => "Unmute track",
        Icon::Headphones => "Solo track",
        Icon::Lock => "Lock track",
        Icon::FolderPlus => "Import",
        Icon::TitleT => "Title",
        _ => {
            let path = icon.path();
            let file = path.rsplit('/').next().unwrap_or(&path);
            let words = file.trim_end_matches(".svg").replace('-', " ");
            let mut chars = words.chars();
            return chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
                .into();
        }
    };
    name.into()
}

/// Goes round the window's stops until an allowed one. `step` moves the keyboard one stop and
/// says where it is now and whether that is allowed; `false` after a whole round without one.
fn find_stop<T: PartialEq>(mut step: impl FnMut() -> Option<(T, bool)>) -> bool {
    let Some((first, mut allowed)) = step() else {
        return false;
    };
    while !allowed {
        match step() {
            Some((at, ok)) if at != first => allowed = ok,
            _ => return false,
        }
    }
    true
}

impl Workspace {
    /// What is open over the page and has the keyboard to itself.
    pub fn overlay_focus(&self) -> Option<&FocusHandle> {
        if let Some(palette) = &self.palette {
            Some(palette.focus())
        } else if self.menu.is_some() {
            Some(&self.menu_focus)
        } else if self.bin.dialog.is_some() {
            Some(&self.bin.dialog_focus)
        } else if self.report.is_some() {
            Some(&self.report_focus)
        } else {
            None
        }
    }

    pub fn next_control(&mut self, _: &NextControl, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to_control(true, window, cx);
    }

    pub fn previous_control(
        &mut self,
        _: &PreviousControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_control(false, window, cx);
    }

    fn move_to_control(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.end_key_steps(cx);
        let overlay = self.overlay_focus().cloned();
        let before = window.focused(cx);
        // GPUI goes round the whole window; what an overlay covers is passed over.
        let found = find_stop(|| {
            if forward {
                window.focus_next(cx);
            } else {
                window.focus_prev(cx);
            }
            let at = window.focused(cx)?;
            let allowed = overlay.as_ref().is_none_or(|o| o.contains(&at, window));
            Some((at, allowed))
        });
        if found {
            // The only stop there is has nothing to show, nor text to select once more.
            if window.focused(cx) != before {
                show_focused(window, cx);
                // Typing in a text field replaces its text then, as in other apps.
                window.dispatch_action(Box::new(SelectAll), cx);
            }
        } else if let Some(before) = before {
            window.focus(&before, cx);
        }
    }

    /// Esc on a control: back to editing, or whatever Esc means to the dialog it is in. With a
    /// key down on a value, the value goes back first; a clip or a tool held by the mouse, which
    /// leaves the keyboard with its row, is let go of.
    pub fn leave_control(&mut self, _: &LeaveControl, window: &mut Window, cx: &mut Context<Self>) {
        if self.cancel_key_steps(cx) || self.cancel_drag(cx) {
            return;
        }
        if self.overlay_focus().is_some() {
            cx.propagate();
        } else {
            window.focus(&self.editor_focus, cx);
        }
    }

    /// The control with the keyboard is gone (a bar closed, a page changed): the shortcuts
    /// must go on working.
    pub fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let to = self.overlay_focus().unwrap_or(&self.editor_focus).clone();
        window.focus(&to, cx);
    }
}

/// The app's keys as GPUI resolves them, for tests here and in the modules that add keys.
#[cfg(test)]
pub(super) mod keymap {
    use super::*;
    use gpui::{KeyContext, Keymap};

    /// What `key` does with the keyboard inside `contexts`, by GPUI's own rules, with the
    /// app's editing keys bound as `commands.rs` binds them.
    pub fn does(key: &'static str, contexts: &[&str]) -> Option<&'static str> {
        let mut bindings = Vec::new();
        for c in commands::COMMANDS {
            for k in c.keys.iter().filter(|k| !k.contains("secondary")) {
                bindings.push(KeyBinding::new(k, WrappedCommand(c.label), Some(c.context)));
            }
        }
        // Another command on Enter, to prove a control keeps it.
        bindings.push(KeyBinding::new(
            "enter",
            WrappedCommand("Enter"),
            Some("Editor && !TextInput"),
        ));
        bindings.extend(key_bindings());
        bindings.extend(crate::ui::value_keys::key_bindings());
        bindings.extend(crate::ui::media_keys::key_bindings());
        bindings.extend(crate::ui::toolbox::key_bindings());
        bindings.extend(crate::ui::deliver::key_bindings());
        let stack: Vec<KeyContext> = contexts
            .iter()
            .map(|c| KeyContext::parse(c).unwrap())
            .collect();
        let (found, _) =
            Keymap::new(bindings).bindings_for_input(&[Keystroke::parse(key).unwrap()], &stack);
        found.first().map(|b| {
            let any = b.action().as_any();
            any.downcast_ref::<WrappedCommand>()
                .map(|c| c.0)
                .unwrap_or_else(|| b.action().name())
        })
    }

    #[derive(Clone, PartialEq, Debug, Action)]
    #[action(no_json, no_register)]
    struct WrappedCommand(&'static str);
}

#[cfg(test)]
mod tests {
    use super::keymap::does;
    use super::*;

    #[test]
    fn a_row_takes_the_arrows() {
        let row = ["Workspace", "Editor", "Control Row"];
        assert_eq!(does("left", &row), Some(PreviousInRow.name()));
        assert_eq!(does("right", &row), Some(NextInRow.name()));
        assert_eq!(does("home", &row), Some(FirstInRow.name()));
        assert_eq!(does("end", &row), Some(LastInRow.name()));
        assert_eq!(does("space", &row), None);
        assert_eq!(does("tab", &row), Some(NextControl.name()));
    }

    #[test]
    fn a_panel_scrolls_just_enough_to_show_a_control() {
        let view = (100.0, 300.0);
        // In view with room around it: nothing moves.
        assert_eq!(reveal(view, (200.0, 24.0)), 0.0);
        assert_eq!(reveal(view, (112.0, 24.0)), 0.0);
        // Above and below: to the edge, with the margin.
        assert_eq!(reveal(view, (60.0, 24.0)), 52.0);
        assert_eq!(reveal(view, (500.0, 24.0)), -136.0);
        // Too long for the panel: its start.
        assert_eq!(reveal(view, (150.0, 400.0)), -38.0);

        // From where it was drawn, and never past the panel's start or end.
        assert_eq!(
            scrolled(view, (500.0, 24.0), -50.0, 400.0),
            (-186.0, -136.0)
        );
        assert_eq!(
            scrolled(view, (500.0, 24.0), -50.0, 150.0),
            (-150.0, -100.0)
        );
        assert_eq!(scrolled(view, (100.0, 24.0), 0.0, 400.0), (0.0, 0.0));
        assert_eq!(scrolled(view, (200.0, 24.0), -500.0, 400.0), (-400.0, 0.0));
    }

    #[test]
    fn a_focused_control_keeps_the_keys_that_press_it() {
        let editor = ["Workspace", "Editor"];
        let button = ["Workspace", "Editor", CONTEXT];
        assert_eq!(does("space", &editor), Some("Play / pause"));
        assert_eq!(does("space", &button), None);
        assert_eq!(does("enter", &editor), Some("Enter"));
        assert_eq!(does("enter", &button), None);
        // The rest of the editing keys go on working from a button.
        for key in ["s", "left", "j", "delete", "home"] {
            assert_eq!(does(key, &button), does(key, &editor), "{key}");
            assert!(does(key, &button).is_some(), "{key}");
        }
        assert_eq!(does("escape", &editor), Some("Deselect"));
        assert_eq!(does("escape", &button), Some(LeaveControl.name()));
        // A dialog's Esc and Enter are its own; it hears them once no binding took them.
        assert_eq!(does("escape", &["Workspace", "ReportDialog"]), None);
    }

    #[test]
    fn tab_moves_everywhere_and_typing_stays_in_the_field() {
        let field = ["Workspace", "Editor", "TextInput"];
        for contexts in [
            &["Workspace", "Editor"][..],
            &["Workspace", "Editor", CONTEXT],
            &["Workspace", CONTEXT],
            &["Workspace", "ReportDialog", CONTEXT],
            &field,
        ] {
            assert_eq!(does("tab", contexts), Some(NextControl.name()));
            assert_eq!(does("shift-tab", contexts), Some(PreviousControl.name()));
        }
        // No command without Ctrl or Cmd is left while a field has the keyboard.
        for c in commands::COMMANDS {
            for k in c.keys.iter().filter(|k| !k.contains("secondary")) {
                assert_eq!(does(k, &field), None, "{k} runs {} while typing", c.label);
            }
        }
    }

    #[test]
    fn a_round_without_an_allowed_stop_ends() {
        // Stops 0..n from `at`, of which `allowed` can take the keyboard.
        let walk = |n: usize, start: usize, allowed: &[usize]| {
            let mut at = start;
            let mut steps = 0;
            let found = find_stop(|| {
                steps += 1;
                assert!(steps <= n + 1, "never ends");
                (n > 0).then(|| {
                    at = (at + 1) % n;
                    (at, allowed.contains(&at))
                })
            });
            found.then_some(at)
        };
        assert_eq!(walk(5, 0, &[0, 1, 2, 3, 4]), Some(1));
        assert_eq!(walk(5, 1, &[0, 4]), Some(4));
        assert_eq!(walk(5, 4, &[4]), Some(4));
        assert_eq!(walk(5, 2, &[]), None);
        assert_eq!(walk(1, 0, &[]), None);
        assert_eq!(walk(0, 0, &[]), None);
    }

    #[test]
    fn every_icon_has_words() {
        assert_eq!(icon_name(Icon::ZoomIn), "Zoom in");
        assert_eq!(icon_name(Icon::Close), "Close");
        assert_eq!(icon_name(Icon::Trash), "Delete");
    }
}
