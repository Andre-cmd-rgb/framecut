//! A small popover menu for right-clicks. Every row runs a command from the `commands!` table
//! and shows its key, so a menu is never the only way to an action.
//!
//! It opens below and to the right of the click, flipped to stay in the window. `↑`/`↓`, `Home`
//! and `End` move, `Enter` or `Space` runs, `Esc` or a click outside closes. The menu keeps the
//! keyboard and screen readers follow the selected row. The native video surface covers GPUI,
//! so a menu over the viewer hides the picture while it is open (as the palette does).

use gpui::{
    AnyElement, Bounds, Context, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Pixels,
    Point, Role, SharedString, Size, Toggled, Window, div, point, prelude::*, px, size,
};

use crate::commands::{self, Command, Run};
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::{TEXT_SMALL, icon, keycap};
use crate::workspace::Workspace;

pub const MENU_W: f32 = 220.0;
pub const ROW_H: f32 = 26.0;
pub const SEPARATOR_H: f32 = 9.0;
/// Padding above the first row and below the last.
const PAD: f32 = 4.0;
/// Space kept between a menu and the window's edge.
const MARGIN: f32 = 4.0;

/// One row: a label, and the command it runs.
#[derive(Clone)]
pub struct MenuItem {
    pub label: SharedString,
    pub run: Option<Run>,
    pub keys: Option<String>,
    pub checked: bool,
    /// Shown dimmed and skipped by the keyboard, with this tooltip.
    pub disabled: Option<SharedString>,
}

impl std::fmt::Debug for MenuItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MenuItem({})", self.label)
    }
}

impl MenuItem {
    /// A row running `command`, labelled `label` (menus may word it for their place).
    pub fn command(
        label: impl Into<SharedString>,
        command: Option<&'static Command>,
        mac: bool,
    ) -> MenuItem {
        MenuItem {
            label: label.into(),
            run: command.map(|c| c.run),
            keys: command.and_then(|c| commands::shortcut(c, mac)),
            checked: false,
            disabled: None,
        }
    }

    pub fn checked(mut self, checked: bool) -> MenuItem {
        self.checked = checked;
        self
    }

    pub fn disabled(mut self, why: impl Into<SharedString>) -> MenuItem {
        self.disabled = Some(why.into());
        self
    }

    fn enabled(&self) -> bool {
        self.disabled.is_none() && self.run.is_some()
    }
}

#[derive(Debug, Clone)]
pub enum MenuRow {
    Item(MenuItem),
    Separator,
}

/// An open menu.
#[derive(Debug, Clone)]
pub struct Menu {
    pub rows: Vec<MenuRow>,
    /// The row the keyboard is on.
    pub selected: Option<usize>,
    /// Top left, in window coordinates.
    pub origin: Point<Pixels>,
}

impl Menu {
    /// A menu for a click at `click` in a window of `window` size.
    pub fn new(rows: Vec<MenuRow>, click: Point<Pixels>, window: Size<Pixels>) -> Menu {
        let mut menu = Menu {
            rows,
            selected: None,
            origin: click,
        };
        menu.origin = place(click, menu.size(), window);
        menu
    }

    pub fn size(&self) -> Size<Pixels> {
        let h: f32 = self
            .rows
            .iter()
            .map(|r| match r {
                MenuRow::Item(_) => ROW_H,
                MenuRow::Separator => SEPARATOR_H,
            })
            .sum();
        size(px(MENU_W), px(h + 2.0 * PAD + 2.0))
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(self.origin, self.size())
    }

    fn item(&self, i: usize) -> Option<&MenuItem> {
        match self.rows.get(i)? {
            MenuRow::Item(item) => Some(item),
            MenuRow::Separator => None,
        }
    }

    /// Moves the keyboard selection to the next (or previous) enabled row, wrapping around.
    pub fn move_selection(&mut self, forward: bool) {
        let n = self.rows.len();
        if n == 0 {
            return;
        }
        let mut i = match (self.selected, forward) {
            (Some(s), _) => s,
            (None, true) => n - 1,
            (None, false) => 0,
        };
        for _ in 0..n {
            i = if forward {
                (i + 1) % n
            } else {
                (i + n - 1) % n
            };
            if self.item(i).is_some_and(MenuItem::enabled) {
                self.selected = Some(i);
                return;
            }
        }
    }

    /// Moves it to the first (or last) enabled row.
    pub fn select_end(&mut self, last: bool) {
        self.selected = None;
        self.move_selection(!last);
    }

    /// What the selected row runs, if it is enabled.
    pub fn selected_run(&self) -> Option<Run> {
        self.selected
            .and_then(|i| self.item(i))
            .filter(|item| item.enabled())
            .and_then(|item| item.run)
    }
}

/// Where a menu of `menu` size opens for a click at `click`: below and to the right, flipped
/// left or up where it would leave the window, and never closer than 4 px to its edges.
pub fn place(click: Point<Pixels>, menu: Size<Pixels>, window: Size<Pixels>) -> Point<Pixels> {
    let axis = |at: f32, len: f32, room: f32| {
        let mut v = at + 2.0;
        if v + len > room - MARGIN {
            v = at - len - 2.0;
        }
        v.min(room - MARGIN - len).max(MARGIN)
    };
    point(
        px(axis(
            f32::from(click.x),
            f32::from(menu.width),
            f32::from(window.width),
        )),
        px(axis(
            f32::from(click.y),
            f32::from(menu.height),
            f32::from(window.height),
        )),
    )
}

impl Workspace {
    /// Opens `rows` as a menu at `click`, taking the keyboard until it closes.
    pub fn open_menu(
        &mut self,
        rows: Vec<MenuRow>,
        click: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = Some(Menu::new(rows, click, window.viewport_size()));
        window.focus(&self.menu_focus, cx);
        // The press that opened it would otherwise give the keyboard back to the editor.
        window.prevent_default();
        cx.notify();
    }

    pub fn close_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            window.focus(&self.editor_focus, cx);
            cx.notify();
        }
    }

    fn run_menu_row(&mut self, run: Run, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(window, cx);
        run(self, window, cx);
    }

    fn menu_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.as_mut() else {
            return;
        };
        match e.keystroke.key.as_str() {
            "escape" => self.close_menu(window, cx),
            "up" => {
                menu.move_selection(false);
                cx.notify();
            }
            "down" => {
                menu.move_selection(true);
                cx.notify();
            }
            "home" | "end" => {
                menu.select_end(e.keystroke.key == "end");
                cx.notify();
            }
            "enter" | "space" => {
                if let Some(run) = menu.selected_run() {
                    self.run_menu_row(run, window, cx);
                }
            }
            _ => {}
        }
        cx.stop_propagation();
    }

    pub fn render_menu(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        let checks = menu
            .rows
            .iter()
            .any(|r| matches!(r, MenuRow::Item(i) if i.checked));
        let rows = menu.rows.iter().enumerate().map(|(i, row)| match row {
            MenuRow::Separator => div()
                .h(px(SEPARATOR_H))
                .flex()
                .items_center()
                .child(div().h(px(1.)).w_full().bg(theme.border_soft))
                .into_any_element(),
            MenuRow::Item(item) => {
                let enabled = item.enabled();
                let active = menu.selected == Some(i);
                let hover = theme.hover;
                let run = item.run;
                div()
                    .id(("menu-row", i))
                    .aria_label(item.label.clone())
                    .map(|d| {
                        if checks {
                            d.role(Role::MenuItemCheckBox)
                                .aria_toggled(Toggled::from(item.checked))
                        } else {
                            d.role(Role::MenuItem)
                        }
                    })
                    .when_some(item.keys.clone(), |d, k| d.aria_keyshortcuts(k))
                    .when(active, |d| d.aria_active_descendant())
                    .h(px(ROW_H))
                    .mx_1()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(px(4.))
                    .text_size(px(TEXT_SMALL))
                    .text_color(if enabled { theme.text } else { theme.text_dim })
                    .when(!enabled, |d| d.opacity(0.6))
                    .when(active, |d| d.bg(theme.accent_soft))
                    .when(enabled && !active, |d| d.hover(move |s| s.bg(hover)))
                    .when(checks, |d| {
                        d.child(div().w(px(14.)).flex_none().when(item.checked, |d| {
                            d.child(icon(Icon::Check, 14., theme.accent_text))
                        }))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .when(item.checked, |d| d.font_weight(FontWeight::MEDIUM))
                            .child(item.label.clone()),
                    )
                    .children(item.keys.clone().map(|k| keycap(k, theme)))
                    .when_some(item.disabled.clone(), |d, why| {
                        d.aria_description(why.clone())
                            .tooltip(crate::ui::tooltip(why, None))
                    })
                    .when_some(run.filter(|_| enabled), |d, run| {
                        d.cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.run_menu_row(run, window, cx)
                            }))
                    })
                    .into_any_element()
            }
        });
        let origin = menu.origin;
        let panel = div()
            .id("menu")
            .role(Role::Menu)
            .key_context("Menu")
            .track_focus(&self.menu_focus)
            .on_key_down(cx.listener(Self::menu_key))
            // On a row or between two, no button of the mouse closes it.
            .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .w(px(MENU_W))
            .py(px(PAD))
            .flex()
            .flex_col()
            .bg(theme.bar)
            .border_1()
            .border_color(theme.border)
            .rounded(px(6.))
            .shadow_md()
            .children(rows);
        let close = cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_menu(window, cx));
        let close_right =
            cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_menu(window, cx));
        Some(
            div()
                .id("menu-backdrop")
                .absolute()
                .inset_0()
                // What is under it neither lights up nor shows its tooltip over the menu.
                .occlude()
                .on_mouse_down(MouseButton::Left, close)
                .on_mouse_down(MouseButton::Right, close_right)
                .child(panel)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(_: &mut Workspace, _: &mut Window, _: &mut Context<Workspace>) {}

    fn item(label: &'static str) -> MenuRow {
        MenuRow::Item(MenuItem {
            label: label.into(),
            run: Some(noop),
            keys: None,
            checked: false,
            disabled: None,
        })
    }

    #[test]
    fn opens_below_right_and_flips_at_the_edges() {
        let win = size(px(960.), px(600.));
        let m = size(px(MENU_W), px(120.));
        assert_eq!(
            place(point(px(100.), px(100.)), m, win),
            point(px(102.), px(102.))
        );
        // Near the right edge: to the left of the click.
        let p = place(point(px(900.), px(100.)), m, win);
        assert_eq!(p.x, px(900. - MENU_W - 2.));
        // Near the bottom: above it.
        let p = place(point(px(100.), px(560.)), m, win);
        assert_eq!(p.y, px(560. - 120. - 2.));
        // Taller than the room above and below: kept inside the window.
        let tall = size(px(MENU_W), px(590.));
        let p = place(point(px(100.), px(300.)), tall, win);
        assert_eq!(p.y, px(MARGIN));
    }

    #[test]
    fn keyboard_skips_separators_and_disabled_rows() {
        let mut rows = vec![
            item("Split"),
            MenuRow::Separator,
            item("Delete"),
            item("Ripple"),
        ];
        if let MenuRow::Item(i) = &mut rows[2] {
            i.disabled = Some("Locked".into());
        }
        let mut m = Menu::new(rows, point(px(10.), px(10.)), size(px(960.), px(600.)));
        assert!(m.selected_run().is_none());
        m.move_selection(true);
        assert_eq!(m.selected, Some(0));
        m.move_selection(true);
        assert_eq!(
            m.selected,
            Some(3),
            "the separator and the disabled row are skipped"
        );
        m.move_selection(true);
        assert_eq!(m.selected, Some(0), "wraps around");
        m.move_selection(false);
        assert_eq!(m.selected, Some(3));
        assert!(m.selected_run().is_some());
        m.select_end(false);
        assert_eq!(m.selected, Some(0));
        m.select_end(true);
        assert_eq!(m.selected, Some(3));
        // Height: three rows, a separator, padding and the border.
        assert_eq!(
            m.size().height,
            px(3. * ROW_H + SEPARATOR_H + 2. * PAD + 2.)
        );
    }
}
