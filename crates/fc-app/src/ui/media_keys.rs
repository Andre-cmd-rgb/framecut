//! The media browser from the keyboard: one stop for Tab, on the clip in the source viewer.
//! Arrows open the one beside it, `Home` and `End` the first and the last, `Del` takes it out
//! of the project.
//!
//! Only the lines on screen are built. While the clip is scrolled out of sight the list itself
//! has the keyboard, and gives it back when the clip is in view again.

use std::rc::Rc;

use gpui::{Action, Context, Div, KeyBinding, Stateful, Window, actions, point, prelude::*, px};

use crate::commands::RemoveMedia;
use crate::ui::focus::{
    self, FirstInRow, LastInRow, NextInRow, PreviousInRow, ROW, Scrolls, ShowControl,
};
use crate::workspace::Workspace;

actions!(media_keys, [ClipAbove, ClipBelow]);

/// The key context of the list of clips, besides that of a control and of a row.
const CLIPS: &str = "MediaClips";
/// Kept free above and below a clip scrolled into view.
const MARGIN: f32 = 12.0;

pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("up", ClipAbove, Some(CLIPS)),
        KeyBinding::new("down", ClipBelow, Some(CLIPS)),
        // Not the clip selected on the timeline.
        KeyBinding::new("delete", RemoveMedia, Some(CLIPS)),
        KeyBinding::new("backspace", RemoveMedia, Some(CLIPS)),
    ]
}

/// Where a key leads from a clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum To {
    Previous,
    Next,
    Above,
    Below,
    First,
    Last,
}

/// Which of `count` clips, `columns` to a line, `to` leads to from the one at `at`. Past an
/// end of the list it stays; below the last full line it is the last clip.
fn beside(at: Option<usize>, to: To, columns: usize, count: usize) -> Option<usize> {
    let last = count.checked_sub(1)?;
    let Some(at) = at else {
        return Some(if to == To::Last { last } else { 0 });
    };
    let on_last_line = at / columns == last / columns;
    Some(match to {
        To::Previous => at.saturating_sub(1),
        To::Next => (at + 1).min(last),
        To::Above => at.checked_sub(columns).unwrap_or(at),
        To::Below if on_last_line => at,
        To::Below => (at + columns).min(last),
        To::First => 0,
        To::Last => last,
    })
}

/// How far down a list `view` high, now scrolled down by `from`, has to be for the line at
/// `top`, `height` high, to be in view: as near as that goes.
fn scrolled_to(from: f32, view: f32, top: f32, height: f32) -> f32 {
    let (start, end) = (top - MARGIN, top + height + MARGIN);
    if start < from || end - start > view {
        start.max(0.0)
    } else {
        from.max(end - view)
    }
}

/// The browser's lines as they are laid out, for the keys.
pub struct ClipLines {
    /// Clips to a line.
    pub columns: usize,
    /// The room above the first line.
    pub margin: f32,
    /// How high each line is, and how many clips it has: none on a day's heading.
    pub lines: Rc<Vec<(f32, usize)>>,
}

impl ClipLines {
    /// Where the line with the clip at `index` is: its top and its height.
    fn place(&self, index: usize) -> Option<(f32, f32)> {
        let (mut top, mut clips) = (self.margin, 0);
        for &(height, n) in self.lines.iter() {
            clips += n;
            if index < clips {
                return Some((top, height));
            }
            top += height;
        }
        None
    }
}

impl Workspace {
    /// Makes `list`, which scrolls over the browser's clips, a stop for Tab with the keys
    /// above. `drawn` says whether the clip in the source viewer is among those built: it has
    /// the keyboard then.
    pub(super) fn keyed_clips(
        &self,
        list: Stateful<Div>,
        lines: ClipLines,
        drawn: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let lines = Rc::new(lines);
        let shown = Rc::clone(&lines);
        let context = format!("{} {ROW} {CLIPS}", focus::CONTEXT);
        let list = list
            .key_context(context.as_str())
            .scrolls_to_controls(&self.bin.scroll)
            .when(!drawn, |d| {
                d.track_focus(&self.bin.focus).on_action(cx.listener(
                    move |this, _: &ShowControl, window, cx| {
                        cx.propagate();
                        this.show_clip(&shown, window);
                    },
                ))
            });
        let list = keyed::<PreviousInRow>(list, To::Previous, &lines, cx);
        let list = keyed::<NextInRow>(list, To::Next, &lines, cx);
        let list = keyed::<ClipAbove>(list, To::Above, &lines, cx);
        let list = keyed::<ClipBelow>(list, To::Below, &lines, cx);
        let list = keyed::<FirstInRow>(list, To::First, &lines, cx);
        keyed::<LastInRow>(list, To::Last, &lines, cx)
    }

    fn step_media(
        &mut self,
        to: To,
        lines: &ClipLines,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let order = self.browser_order();
        let at = self
            .selected_media
            .and_then(|m| order.iter().position(|id| *id == m));
        let next = beside(at, to, lines.columns, order.len());
        if let Some(next) = next.filter(|n| Some(*n) != at) {
            self.select_media(order[next], cx);
        }
        self.show_clip(lines, window);
    }

    /// Scrolls the clip in the source viewer into view.
    fn show_clip(&mut self, lines: &ClipLines, window: &mut Window) {
        let order = self.browser_order();
        let at = self
            .selected_media
            .and_then(|m| order.iter().position(|id| *id == m));
        let Some((top, height)) = at.and_then(|at| lines.place(at)) else {
            return;
        };
        let scroll = &self.bin.scroll;
        let (offset, view) = (scroll.offset(), f32::from(scroll.bounds().size.height));
        let from = -f32::from(offset.y);
        let to = scrolled_to(from, view, top, height);
        if to != from {
            scroll.set_offset(point(offset.x, px(-to)));
            window.refresh();
        }
    }
}

fn keyed<A: Action>(
    list: Stateful<Div>,
    to: To,
    lines: &Rc<ClipLines>,
    cx: &Context<Workspace>,
) -> Stateful<Div> {
    let lines = Rc::clone(lines);
    list.on_action(
        cx.listener(move |this, _: &A, window, cx| this.step_media(to, &lines, window, cx)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::focus::keymap::does;

    #[test]
    fn arrows_go_through_the_grid_and_stay_in_it() {
        // Three to a line, eight in all: the last line has two.
        let go = |at, to| beside(Some(at), to, 3, 8).unwrap();
        assert_eq!((go(1, To::Previous), go(0, To::Previous)), (0, 0));
        assert_eq!((go(2, To::Next), go(7, To::Next)), (3, 7));
        assert_eq!((go(4, To::Above), go(1, To::Above)), (1, 1));
        assert_eq!((go(4, To::Below), go(5, To::Below)), (7, 7));
        assert_eq!((go(6, To::Below), go(7, To::Below)), (6, 7));
        assert_eq!((go(4, To::First), go(4, To::Last)), (0, 7));
        // Nothing is open yet, or there is nothing.
        assert_eq!(beside(None, To::Below, 3, 8), Some(0));
        assert_eq!(beside(None, To::Last, 1, 8), Some(7));
        assert_eq!(beside(None, To::Next, 1, 0), None);
    }

    #[test]
    fn a_clip_scrolls_into_view_no_further_than_it_must() {
        // In view already.
        assert_eq!(scrolled_to(100.0, 400.0, 200.0, 50.0), 100.0);
        // Below and above.
        assert_eq!(scrolled_to(100.0, 400.0, 480.0, 50.0), 142.0);
        assert_eq!(scrolled_to(100.0, 400.0, 60.0, 50.0), 48.0);
        assert_eq!(scrolled_to(100.0, 400.0, 0.0, 50.0), 0.0);
        // A view lower than the line shows its top.
        assert_eq!(scrolled_to(0.0, 40.0, 100.0, 50.0), 88.0);
    }

    #[test]
    fn a_clip_is_on_its_line_under_the_headings() {
        let list = ClipLines {
            columns: 1,
            margin: 0.0,
            lines: Rc::new(vec![(32.0, 0), (47.0, 1), (47.0, 1), (32.0, 0), (47.0, 1)]),
        };
        assert_eq!(list.place(0), Some((32.0, 47.0)));
        assert_eq!(list.place(2), Some((158.0, 47.0)));
        assert_eq!(list.place(3), None);
        let grid = ClipLines {
            columns: 3,
            margin: 10.0,
            lines: Rc::new(vec![(140.0, 3), (140.0, 2)]),
        };
        assert_eq!(grid.place(4), Some((150.0, 140.0)));
    }

    /// `Del` on a clip of the browser must not delete the one selected on the timeline.
    #[test]
    fn the_list_has_its_keys_to_itself() {
        let list = ["Workspace", "Editor", "Control Row MediaClips"];
        let clip = ["Workspace", "Editor", "Control Row MediaClips", "Control"];
        for contexts in [&list[..], &clip[..]] {
            assert_eq!(does("up", contexts), Some(ClipAbove.name()));
            assert_eq!(does("left", contexts), Some(PreviousInRow.name()));
            assert_eq!(does("delete", contexts), Some(RemoveMedia.name()));
            assert_eq!(does("space", contexts), None);
            assert_eq!(does("escape", contexts), Some(focus::LeaveControl.name()));
        }
    }
}
