//! A text field: single- or multi-line, with selection, clipboard and IME composition (titles
//! are typed in Arabic too).
//!
//! The editing rules live in [`TextModel`], which tests drive directly; [`TextInput`] is the
//! GPUI view around it. It implements GPUI's `EntityInputHandler`, so the platform's input
//! method composes text in place (the marked range is underlined until it is committed).
//!
//! `Enter` commits, `Esc` reverts, and losing focus commits. The owner hears about it through
//! [`TextInputEvent`]. The caret is a steady line: nothing blinks and no timer runs. The key
//! context is `TextInput`, which `Editor` key bindings exclude, so typing never edits the
//! timeline. Undo and redo in a field go through its own [`TextHistory`]; with nothing left
//! there they do nothing, rather than reach the project behind it.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Action, App, Bounds, ClipboardItem, Context, CursorStyle, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hsla,
    KeyBinding, KeyBindingContextPredicate, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Role, ShapedLine, SharedString, Style, Subscription, TextRun,
    UTF16Selection, UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, relative,
    size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::{Theme, mono_font};
use crate::ui::TEXT_SMALL;
use crate::ui::focus::{ShowControl, show_focused};
use crate::ui::text_geometry::{LineGeometry, line_origin, reads_right_to_left};
use crate::ui::text_history::{Kind, Selection, Step, TextHistory};

/// Height of one line of text in a field.
pub const LINE_H: f32 = 22.0;
/// From the inside top of the field (below its 1 px border) to the top of its 16 px text line,
/// so 12 px text sits centered in the 22 px field.
const TEXT_TOP: f32 = 2.0;
/// From the border to the text, left and right.
const PAD_X: f32 = 6.0;

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        Home,
        End,
        SelectHome,
        SelectEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Confirm,
        Cancel,
        Newline,
    ]
);

pub const CONTEXT: &str = "TextInput";

/// The keys a focused field handles itself. Bound in the `TextInput` context, which is deeper
/// than `Editor`, so these win while a field has focus. `secondary-` (Ctrl, or Cmd on macOS)
/// needs the host OS, which only `KeyBinding::load` resolves; `KeyBinding::new` panics on it.
pub fn key_bindings(cx: &App) -> Vec<KeyBinding> {
    let c = Some(CONTEXT);
    let predicate = Rc::new(KeyBindingContextPredicate::parse(CONTEXT).expect("valid key context"));
    let secondary = |key: &str, action: Box<dyn Action>| {
        KeyBinding::load(key, action, Some(Rc::clone(&predicate)), false, None, cx)
            .expect("valid key binding")
    };
    vec![
        KeyBinding::new("backspace", Backspace, c),
        KeyBinding::new("shift-backspace", Backspace, c),
        KeyBinding::new("delete", Delete, c),
        KeyBinding::new("left", Left, c),
        KeyBinding::new("right", Right, c),
        KeyBinding::new("up", Up, c),
        KeyBinding::new("down", Down, c),
        KeyBinding::new("shift-left", SelectLeft, c),
        KeyBinding::new("shift-right", SelectRight, c),
        KeyBinding::new("home", Home, c),
        KeyBinding::new("end", End, c),
        KeyBinding::new("shift-home", SelectHome, c),
        KeyBinding::new("shift-end", SelectEnd, c),
        secondary("secondary-a", Box::new(SelectAll)),
        secondary("secondary-c", Box::new(Copy)),
        secondary("secondary-x", Box::new(Cut)),
        secondary("secondary-v", Box::new(Paste)),
        secondary("secondary-z", Box::new(Undo)),
        secondary("secondary-y", Box::new(Redo)),
        secondary("secondary-shift-z", Box::new(Redo)),
        KeyBinding::new("enter", Confirm, c),
        KeyBinding::new("shift-enter", Newline, c),
        KeyBinding::new("escape", Cancel, c),
    ]
}

/// The text, the selection and the composition of one field. Offsets are UTF-8 byte offsets on
/// grapheme boundaries; the IME speaks UTF-16, converted at the edge.
#[derive(Debug, Clone)]
pub struct TextModel {
    text: String,
    selected: Range<usize>,
    /// The caret is at the selection's start (a selection made leftwards).
    reversed: bool,
    /// Text the input method is still composing.
    marked: Option<Range<usize>>,
    /// The text and selection before the composition started, to undo it as one step.
    composing: Option<(String, Selection)>,
    /// The text when the field was last committed, for `Esc`.
    original: String,
    history: TextHistory,
    multiline: bool,
    max_chars: Option<usize>,
    /// Characters the field takes; others are dropped as they are typed or pasted.
    accepts: Option<fn(char) -> bool>,
    /// The last input lost characters to `max_chars` or `accepts`.
    refused: bool,
}

impl TextModel {
    pub fn new(text: impl Into<String>, multiline: bool) -> TextModel {
        let text: String = text.into();
        let end = text.len();
        TextModel {
            original: text.clone(),
            text,
            selected: end..end,
            reversed: false,
            marked: None,
            composing: None,
            history: TextHistory::default(),
            multiline,
            max_chars: None,
            accepts: None,
            refused: false,
        }
    }

    pub fn with_max_chars(mut self, max: usize) -> TextModel {
        self.max_chars = Some(max);
        self
    }

    pub fn set_max_chars(&mut self, max: usize) {
        self.max_chars = Some(max);
    }

    pub fn with_filter(mut self, accepts: fn(char) -> bool) -> TextModel {
        self.accepts = Some(accepts);
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn selected_range(&self) -> Range<usize> {
        self.selected.clone()
    }

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked.clone()
    }

    pub fn is_multiline(&self) -> bool {
        self.multiline
    }

    /// Whether the last input was cut short (too long, or characters the field doesn't take).
    pub fn refused(&self) -> bool {
        self.refused
    }

    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selected.start
        } else {
            self.selected.end
        }
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selected.clone()]
    }

    /// Whether the text differs from what was last committed.
    pub fn is_changed(&self) -> bool {
        self.text != self.original
    }

    /// Replaces everything (the owner's value changed) and forgets the old original and what
    /// could be undone: it was about another text.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.original = self.text.clone();
        let end = self.text.len();
        self.selected = end..end;
        self.reversed = false;
        self.marked = None;
        self.composing = None;
        self.history.clear();
        self.refused = false;
    }

    /// `Enter` or focus lost: the text becomes the new original. Returns it.
    pub fn commit(&mut self) -> String {
        self.unmark();
        self.history.seal();
        self.refused = false;
        self.original = self.text.clone();
        self.text.clone()
    }

    /// `Esc`: back to the last committed text.
    pub fn revert(&mut self) {
        let original = self.original.clone();
        self.set_text(original);
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        self.selected = offset..offset;
        self.reversed = false;
        self.history.seal();
    }

    /// Extends the selection so the caret is at `offset`.
    pub fn select_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        if self.reversed {
            self.selected.start = offset;
        } else {
            self.selected.end = offset;
        }
        if self.selected.end < self.selected.start {
            self.reversed = !self.reversed;
            self.selected = self.selected.end..self.selected.start;
        }
        self.history.seal();
    }

    pub fn select_all(&mut self) {
        self.selected = 0..self.text.len();
        self.reversed = false;
        self.history.seal();
    }

    fn selection(&self) -> Selection {
        Selection {
            range: self.selected.clone(),
            reversed: self.reversed,
        }
    }

    /// One character to the left: back in the text, or on in a line that reads right to left.
    pub fn left(&mut self, extend: bool) {
        self.step(self.cursor_line_reads_right_to_left(), extend);
    }

    pub fn right(&mut self, extend: bool) {
        self.step(!self.cursor_line_reads_right_to_left(), extend);
    }

    fn cursor_line_reads_right_to_left(&self) -> bool {
        reads_right_to_left(&self.text[self.line_of(self.cursor())])
    }

    fn step(&mut self, forward: bool, extend: bool) {
        let to = match (extend || self.selected.is_empty(), forward) {
            (true, true) => self.next_boundary(self.cursor()),
            (true, false) => self.previous_boundary(self.cursor()),
            // A selection collapses to the end it is left by.
            (false, true) => self.selected.end,
            (false, false) => self.selected.start,
        };
        self.go(to, extend);
    }

    /// The start of the caret's line.
    pub fn home(&mut self, extend: bool) {
        let to = self.line_of(self.cursor()).start;
        self.go(to, extend);
    }

    /// The end of the caret's line.
    pub fn end(&mut self, extend: bool) {
        let to = self.line_of(self.cursor()).end;
        self.go(to, extend);
    }

    /// One line up or down, at the same column (`false` when there is no line there).
    pub fn vertical(&mut self, down: bool) -> bool {
        let lines = self.lines();
        let cursor = self.cursor();
        let i = lines
            .iter()
            .position(|l| l.contains(&cursor) || l.end == cursor)
            .unwrap_or(0);
        let target = if down { i + 1 } else { i.wrapping_sub(1) };
        let Some(line) = lines.get(target) else {
            return false;
        };
        let column = self.text[lines[i].start..cursor].graphemes(true).count();
        let to = self.text[line.clone()]
            .grapheme_indices(true)
            .nth(column)
            .map_or(line.end, |(o, _)| line.start + o);
        self.move_to(to);
        true
    }

    fn go(&mut self, to: usize, extend: bool) {
        if extend {
            self.select_to(to);
        } else {
            self.move_to(to);
        }
    }

    pub fn backspace(&mut self) {
        if self.selected.is_empty() && self.marked.is_none() {
            let prev = self.previous_boundary(self.cursor());
            self.edit(prev..self.cursor(), "", Kind::Erased);
        } else {
            self.replace(None, "");
        }
    }

    pub fn delete(&mut self) {
        if self.selected.is_empty() && self.marked.is_none() {
            let next = self.next_boundary(self.cursor());
            self.edit(self.cursor()..next, "", Kind::Erased);
        } else {
            self.replace(None, "");
        }
    }

    /// What the field keeps of `new`: line breaks become spaces in a single-line field, and
    /// characters it doesn't take are dropped. Sets `refused` when something was dropped.
    fn sanitize(&mut self, new: &str, replaced: usize) -> String {
        let mut out: String = new
            .replace("\r\n", "\n")
            .chars()
            .filter(|c| *c != '\r')
            .map(|c| if c == '\n' && !self.multiline { ' ' } else { c })
            .collect();
        if let Some(accepts) = self.accepts {
            let before = out.len();
            out.retain(|c| c == '\n' || accepts(c));
            self.refused |= out.len() != before;
        }
        if let Some(max) = self.max_chars {
            let kept = self.text.chars().count() - replaced;
            let room = max.saturating_sub(kept);
            if out.chars().count() > room {
                out = out.chars().take(room).collect();
                self.refused = true;
            }
        }
        out
    }

    /// Replaces `range` (byte offsets; else the composition, else the selection) with `new`.
    pub fn replace(&mut self, range: Option<Range<usize>>, new: &str) {
        let kind = if is_one_character(new) {
            Kind::Typed
        } else {
            Kind::Whole
        };
        self.edit(self.target(range), new, kind);
    }

    fn edit(&mut self, range: Range<usize>, new: &str, kind: Kind) {
        self.refused = false;
        let before = self.selection();
        let replaced = self.text[range.clone()].chars().count();
        let new = self.sanitize(new, replaced);
        let removed = self.text[range.clone()].to_string();
        self.text.replace_range(range.clone(), &new);
        let at = range.start + new.len();
        self.selected = at..at;
        self.reversed = false;
        if self.composing.is_some() {
            self.unmark();
        } else {
            self.history.record(Step {
                at: range.start,
                removed,
                inserted: new,
                before,
                after: self.selection(),
                kind,
            });
        }
    }

    /// Takes back the last step typed here. `false` when there is none.
    pub fn undo(&mut self) -> bool {
        self.unmark();
        let Some(s) = self.history.undo().cloned() else {
            return false;
        };
        self.restore(s.at..s.at + s.inserted.len(), &s.removed, s.before)
    }

    pub fn redo(&mut self) -> bool {
        self.unmark();
        let Some(s) = self.history.redo().cloned() else {
            return false;
        };
        self.restore(s.at..s.at + s.removed.len(), &s.inserted, s.after)
    }

    fn restore(&mut self, range: Range<usize>, text: &str, selection: Selection) -> bool {
        self.text.replace_range(range, text);
        self.selected = selection.range;
        self.reversed = selection.reversed;
        // Text always comes back whole, also when there is less room for it by now.
        self.refused = self
            .max_chars
            .is_some_and(|max| self.text.chars().count() > max);
        true
    }

    /// Composition: replaces like [`TextModel::replace`] and marks the new text as still being
    /// composed. `selected_in_new` is the selection inside the new text, in bytes.
    pub fn replace_and_mark(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        selected_in_new: Option<Range<usize>>,
    ) {
        self.refused = false;
        let before = self.selection();
        self.composing
            .get_or_insert_with(|| (self.text.clone(), before));
        let range = self.target(range);
        let replaced = self.text[range.clone()].chars().count();
        let new = self.sanitize(new, replaced);
        self.text.replace_range(range.clone(), &new);
        let start = range.start;
        self.marked = (!new.is_empty()).then(|| start..start + new.len());
        self.selected = match selected_in_new {
            Some(s) => {
                let a = self.clamp(start + s.start.min(new.len()));
                let b = self.clamp(start + s.end.min(new.len()));
                a.min(b)..a.max(b)
            }
            None => start + new.len()..start + new.len(),
        };
        self.reversed = false;
        if self.marked.is_none() {
            self.unmark();
        }
    }

    /// The input method finished composing: the composed text stays as typed, and is one step
    /// to undo. A single composed character (an accent, a Hangul syllable) groups into words
    /// like a typed one.
    pub fn unmark(&mut self) {
        self.marked = None;
        if let Some((text, before)) = self.composing.take()
            && let Some(mut step) = Step::between(&text, &self.text, before, self.selection())
        {
            if is_one_character(&step.inserted) {
                step.kind = Kind::Typed;
            }
            self.history.record(step);
        }
    }

    fn target(&self, range: Option<Range<usize>>) -> Range<usize> {
        let r = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selected.clone());
        let (a, b) = (self.clamp(r.start), self.clamp(r.end));
        a.min(b)..a.max(b)
    }

    fn clamp(&self, offset: usize) -> usize {
        let mut o = offset.min(self.text.len());
        while !self.text.is_char_boundary(o) {
            o -= 1;
        }
        o
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .rev()
            .find_map(|(i, _)| (i < offset).then_some(i))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.text
            .grapheme_indices(true)
            .find_map(|(i, _)| (i > offset).then_some(i))
            .unwrap_or(self.text.len())
    }

    /// Byte ranges of the lines, without their line breaks. Always at least one.
    pub fn lines(&self) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut start = 0;
        for (i, c) in self.text.char_indices() {
            if c == '\n' {
                out.push(start..i);
                start = i + 1;
            }
        }
        out.push(start..self.text.len());
        out
    }

    fn line_of(&self, offset: usize) -> Range<usize> {
        self.lines()
            .into_iter()
            .find(|l| l.contains(&offset) || l.end == offset)
            .unwrap_or(0..0)
    }

    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        self.text[..self.clamp(offset)].encode_utf16().count()
    }

    pub fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf16 = 0;
        for (i, c) in self.text.char_indices() {
            if utf16 >= offset {
                return i;
            }
            utf16 += c.len_utf16();
        }
        self.text.len()
    }

    pub fn range_to_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(r.start)..self.offset_to_utf16(r.end)
    }

    pub fn range_from_utf16(&self, r: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(r.start)..self.offset_from_utf16(r.end)
    }
}

fn is_one_character(text: &str) -> bool {
    text.graphemes(true).count() == 1
}

/// What a field tells its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The text changed while typing (not yet committed).
    Changed,
    /// `Enter` (or focus lost) with this text.
    Commit(String),
    /// `Esc`: the text went back to the last committed one.
    Cancel,
    /// `↑` (+1) or `↓` (−1) in a single-line field, for fields that step a value.
    Step(i32),
}

/// A focusable text field.
pub struct TextInput {
    focus: FocusHandle,
    pub model: TextModel,
    placeholder: SharedString,
    /// What the field is for, to screen readers.
    name: SharedString,
    description: Option<SharedString>,
    mono: bool,
    /// Without a box of its own, in the text size around it.
    bare: bool,
    /// Drawn with an error border (the owner's validation said no).
    invalid: bool,
    /// Lines placed at the last paint, and where, for the mouse and the IME.
    layout: Vec<PlacedLine>,
    bounds: Option<Bounds<Pixels>>,
    /// The whole field, with its padding and border.
    frame: Option<Bounds<Pixels>>,
    /// To be scrolled into view, once it is drawn where it is now.
    show: bool,
    /// Where the caret's line starts, when it is longer than the field.
    scroll: f32,
    selecting: bool,
    /// Committed or cancelled since the field last took focus, so losing focus adds nothing.
    finished: bool,
    _blur: Subscription,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TextInput {
    pub fn new(model: TextModel, window: &mut Window, cx: &mut Context<Self>) -> TextInput {
        let focus = cx.focus_handle().tab_stop(true);
        let blur = cx.on_blur(&focus, window, |this, _, cx| {
            if !this.finished {
                this.finished = true;
                let text = this.model.commit();
                cx.emit(TextInputEvent::Commit(text));
                cx.notify();
            }
        });
        TextInput {
            focus,
            model,
            placeholder: SharedString::default(),
            name: SharedString::default(),
            description: None,
            mono: false,
            bare: false,
            invalid: false,
            layout: Vec::new(),
            scroll: 0.0,
            bounds: None,
            frame: None,
            show: false,
            selecting: false,
            finished: false,
            _blur: blur,
        }
    }

    /// What an empty field says it is for.
    pub fn set_placeholder(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let text = text.into();
        if self.placeholder != text {
            self.placeholder = text;
            cx.notify();
        }
    }

    /// What screen readers call the field.
    pub fn named(mut self, name: impl Into<SharedString>) -> TextInput {
        self.name = name.into();
        self
    }

    pub fn set_name(&mut self, name: impl Into<SharedString>) {
        self.name = name.into();
    }

    /// What more there is to say about it: the list entry that `Enter` takes.
    pub fn set_description(&mut self, description: Option<SharedString>) {
        self.description = description;
    }

    /// Draws no box, for a field that is part of something larger.
    pub fn bare(mut self) -> TextInput {
        self.bare = true;
        self
    }

    /// Monospace digits, for timecode.
    pub fn with_mono(mut self) -> TextInput {
        self.mono = true;
        self
    }

    /// Draws the border of a value that can't be used. The text is not finished then: the
    /// owner hears about it once more when the field loses the keyboard.
    pub fn set_invalid(&mut self, invalid: bool, cx: &mut Context<Self>) {
        if self.invalid != invalid {
            self.invalid = invalid;
            self.finished &= !invalid;
            cx.notify();
        }
    }

    pub fn is_invalid(&self) -> bool {
        self.invalid
    }

    /// Whether `at` (in the window) is over the field as last drawn.
    pub fn contains(&self, at: Point<Pixels>) -> bool {
        self.frame.is_some_and(|b| b.contains(&at))
    }

    pub fn text(&self) -> &str {
        self.model.text()
    }

    /// Gives the field focus with all of its text selected, so typing replaces it, and scrolls
    /// it into view.
    pub fn focus_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.select_all();
        self.show = true;
        self.finished = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finished = false;
        window.notify_text_input_changed(&self.focus);
        cx.emit(TextInputEvent::Changed);
        cx.notify();
    }

    fn moved(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        self.model.backspace();
        self.changed(window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        self.model.delete();
        self.changed(window, cx);
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        self.model.left(false);
        self.moved(window, cx);
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        self.model.right(false);
        self.moved(window, cx);
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.is_multiline() {
            if self.model.vertical(false) {
                self.moved(window, cx);
            }
        } else {
            cx.emit(TextInputEvent::Step(1));
        }
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.is_multiline() {
            if self.model.vertical(true) {
                self.moved(window, cx);
            }
        } else {
            cx.emit(TextInputEvent::Step(-1));
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.model.left(true);
        self.moved(window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.model.right(true);
        self.moved(window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.model.home(false);
        self.moved(window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.model.end(false);
        self.moved(window, cx);
    }

    fn select_home(&mut self, _: &SelectHome, window: &mut Window, cx: &mut Context<Self>) {
        self.model.home(true);
        self.moved(window, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.model.end(true);
        self.moved(window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.model.select_all();
        self.moved(window, cx);
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.model.selected_text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.model.selected_text().to_string();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.model.replace(None, "");
            self.changed(window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.model.replace(None, &text);
            self.changed(window, cx);
        }
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.undo() {
            self.changed(window, cx);
        }
    }

    fn redo(&mut self, _: &Redo, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.redo() {
            self.changed(window, cx);
        }
    }

    fn confirm(&mut self, _: &Confirm, _: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        let text = self.model.commit();
        cx.emit(TextInputEvent::Commit(text));
        cx.notify();
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.is_multiline() {
            self.model.replace(None, "\n");
            self.changed(window, cx);
        }
    }

    fn cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        self.model.revert();
        window.notify_text_input_changed(&self.focus);
        cx.emit(TextInputEvent::Cancel);
        cx.notify();
    }

    fn index_for_position(&self, position: Point<Pixels>) -> usize {
        let Some(bounds) = self.bounds else {
            return 0;
        };
        let lines = self.model.lines();
        let row = ((f32::from(position.y - bounds.top())) / LINE_H).floor();
        let row = (row.max(0.0) as usize).min(lines.len().saturating_sub(1));
        let Some(line) = self.layout.get(row) else {
            return self.model.text().len();
        };
        let range = &lines[row];
        let x = f32::from(position.x - bounds.left()) - line.origin;
        range.start + line.geometry.offset_at(x).min(range.len())
    }

    fn on_mouse_down(&mut self, e: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.finished = false;
        window.focus(&self.focus, cx);
        if e.click_count >= 2 {
            self.model.select_all();
        } else {
            let at = self.index_for_position(e.position);
            if e.modifiers.shift {
                self.model.select_to(at);
            } else {
                self.model.move_to(at);
            }
            self.selecting = true;
        }
        self.moved(window, cx);
    }

    fn on_mouse_move(&mut self, e: &MouseMoveEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            let at = self.index_for_position(e.position);
            self.model.select_to(at);
            self.moved(window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.selecting = false;
    }

    /// The pixel position of byte `offset` relative to the text's top left.
    fn position_of(&self, offset: usize) -> Option<Point<Pixels>> {
        let lines = self.model.lines();
        let row = lines
            .iter()
            .position(|l| l.contains(&offset) || l.end == offset)?;
        let line = self.layout.get(row)?;
        Some(point(
            px(line.origin + line.geometry.caret(offset - lines[row].start)),
            px(row as f32 * LINE_H),
        ))
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.model.range_from_utf16(&range_utf16);
        actual_range.replace(self.model.range_to_utf16(&range));
        Some(self.model.text()[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.model.range_to_utf16(&self.model.selected_range()),
            reversed: self.model.reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let r = self.model.range_from_utf16(&range_utf16);
        self.model.move_to(r.start);
        self.model.select_to(r.end);
        self.moved(window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.model.offset_to_utf16(self.model.text().len()))
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.model
            .marked_range()
            .map(|r| self.model.range_to_utf16(&r))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.unmark();
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16.map(|r| self.model.range_from_utf16(&r));
        self.model.replace(range, new_text);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16.map(|r| self.model.range_from_utf16(&r));
        // The selection inside the new text arrives in UTF-16 units of that text.
        let selected = new_selected_range_utf16.map(|s| {
            let byte = |u: usize| {
                let mut units = 0;
                for (i, c) in new_text.char_indices() {
                    if units >= u {
                        return i;
                    }
                    units += c.len_utf16();
                }
                new_text.len()
            };
            byte(s.start)..byte(s.end)
        });
        self.model.replace_and_mark(range, new_text, selected);
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.model.range_from_utf16(&range_utf16);
        let start = self.position_of(range.start)?;
        let end = self.position_of(range.end).unwrap_or(start);
        let end_x = if end.y == start.y { end.x } else { start.x };
        Some(Bounds::from_corners(
            point(bounds.left() + start.x, bounds.top() + start.y),
            point(bounds.left() + end_x, bounds.top() + start.y + px(LINE_H)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        p: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        self.bounds?;
        let index = self.index_for_position(p);
        Some(self.model.offset_to_utf16(index))
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        let focused = self.focus.is_focused(window);
        let border = if self.invalid || self.model.refused() {
            theme.error
        } else if focused {
            theme.accent
        } else {
            theme.border_soft
        };
        let lines = self.model.lines().len().max(1) as f32;
        div()
            .id("text-input")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .role(if self.model.is_multiline() {
                Role::MultilineTextInput
            } else {
                Role::TextInput
            })
            .aria_label(self.name.clone())
            .aria_value(self.model.text().to_string())
            .aria_placeholder(self.placeholder.clone())
            .when_some(self.description.clone(), |d, text| d.aria_description(text))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(|this, show: &ShowControl, _, cx| {
                if let Some(frame) = this.frame {
                    show.answer(frame);
                }
                cx.propagate();
            }))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::undo))
            .on_action(cx.listener(Self::redo))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::cancel))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .h(px(LINE_H * lines))
            .overflow_hidden()
            .border_1()
            .map(|d| {
                if self.bare {
                    d.border_color(gpui::transparent_black())
                } else {
                    d.px(px(PAD_X))
                        .rounded(px(3.))
                        .bg(theme.sunken)
                        .border_color(border)
                        .text_size(px(TEXT_SMALL))
                }
            })
            .child(TextElement { input: cx.entity() })
    }
}

/// Paints the lines, the selection, the composition underline and the caret, and registers
/// the field with the platform's input method.
struct TextElement {
    input: Entity<TextInput>,
}

/// Where one line's characters are, and where the line starts in the field.
struct PlacedLine {
    geometry: LineGeometry,
    origin: f32,
}

struct Painted {
    lines: Vec<ShapedLine>,
    placed: Vec<PlacedLine>,
    scroll: f32,
    quads: Vec<gpui::PaintQuad>,
    caret: Option<gpui::PaintQuad>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = Painted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let lines = self.input.read(cx).model.lines().len().max(1) as f32;
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        // The field's border takes a pixel at the top and the bottom.
        style.size.height = px(LINE_H * lines - 2.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Painted {
        let theme = cx.global::<Theme>().clone();
        let input = self.input.read(cx);
        let model = &input.model;
        let style = window.text_style();
        let font = if input.mono {
            mono_font()
        } else {
            style.font()
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let empty = model.text().is_empty();
        let focused = input.focus.is_focused(window);
        let top = bounds.top() + px(TEXT_TOP);
        let field = f32::from(bounds.size.width);
        let cursor = model.cursor();
        let rows = model.lines();
        let caret_row = rows
            .iter()
            .position(|l| l.contains(&cursor) || l.end == cursor)
            .unwrap_or(0);
        let mut scroll = 0.0;
        let mut lines = Vec::new();
        let mut placed = Vec::new();
        let mut quads = Vec::new();
        let marked = model.marked_range();
        let selected = model.selected_range();
        for (row, range) in rows.iter().cloned().enumerate() {
            let (text, color): (SharedString, Hsla) = if empty {
                (input.placeholder.clone(), theme.text_dim)
            } else {
                (model.text()[range.clone()].to_string().into(), theme.text)
            };
            let run = |len: usize, underline: bool| TextRun {
                len,
                font: font.clone(),
                color,
                background_color: None,
                underline: underline.then_some(UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.),
                    wavy: false,
                }),
                strikethrough: None,
            };
            // The composition is underlined where it falls on this line.
            let runs: Vec<TextRun> = match marked.as_ref().filter(|_| !empty) {
                Some(m) if m.start < range.end && m.end > range.start => {
                    let a = m.start.max(range.start) - range.start;
                    let b = m.end.min(range.end) - range.start;
                    [run(a, false), run(b - a, true), run(range.len() - b, false)]
                        .into_iter()
                        .filter(|r| r.len > 0)
                        .collect()
                }
                _ => vec![run(text.len(), false)],
            };
            let line = window
                .text_system()
                .shape_line(text, font_size, &runs, None);
            let geometry = LineGeometry::of(&line);
            let caret_x = (focused && row == caret_row).then(|| {
                if empty {
                    0.0
                } else {
                    geometry.caret(cursor - range.start)
                }
            });
            let origin = line_origin(
                input.scroll,
                geometry.width,
                field,
                caret_x,
                geometry.right_to_left,
            );
            if caret_x.is_some() {
                scroll = origin;
            }
            let y = top + px(row as f32 * LINE_H);
            // Shown only where typing would replace it.
            if focused
                && !empty
                && !selected.is_empty()
                && selected.start <= range.end
                && selected.end >= range.start
            {
                let a = selected.start.max(range.start) - range.start;
                let b = selected.end.min(range.end) - range.start;
                let mut spans = geometry.spans(&(a..b));
                // A selected line break shows as a little extra width.
                if selected.end > range.end {
                    let x = geometry.caret(range.len());
                    spans.push(if geometry.right_to_left {
                        (x - 4.0, x)
                    } else {
                        (x, x + 4.0)
                    });
                }
                for (x0, x1) in spans {
                    quads.push(fill(
                        Bounds::new(
                            point(bounds.left() + px(origin + x0), y),
                            size(px(x1 - x0), px(16.)),
                        ),
                        theme.accent_soft,
                    ));
                }
            }
            lines.push(line);
            placed.push(PlacedLine { geometry, origin });
        }
        // A steady caret: drawn while focused, never blinking.
        let caret = (focused && selected.is_empty()).then(|| {
            let x = if empty {
                0.0
            } else {
                let line = &placed[caret_row];
                line.origin + line.geometry.caret(cursor - rows[caret_row].start)
            };
            fill(
                Bounds::new(
                    point(bounds.left() + px(x), top + px(caret_row as f32 * LINE_H)),
                    size(px(1.), px(16.)),
                ),
                theme.text,
            )
        });
        Painted {
            lines,
            placed,
            scroll,
            quads,
            caret,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        painted: &mut Painted,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus = self.input.read(cx).focus.clone();
        window.handle_input(
            &focus,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for q in painted.quads.drain(..) {
            window.paint_quad(q);
        }
        let top = bounds.top() + px(TEXT_TOP);
        for (row, line) in painted.lines.iter().enumerate() {
            let _ = line.paint(
                point(
                    bounds.left() + px(painted.placed[row].origin),
                    top + px(row as f32 * LINE_H),
                ),
                px(16.),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        if let Some(caret) = painted.caret.take() {
            window.paint_quad(caret);
        }
        let placed = std::mem::take(&mut painted.placed);
        let scroll = painted.scroll;
        let show = self.input.update(cx, |input, _| {
            let pad = px(if input.bare { 1. } else { PAD_X + 1. });
            input.layout = placed;
            input.scroll = scroll;
            input.bounds = Some(Bounds::new(point(bounds.left(), top), bounds.size));
            input.frame = Some(bounds.extend(gpui::Edges {
                top: px(1.),
                right: pad,
                bottom: px(1.),
                left: pad,
            }));
            std::mem::take(&mut input.show)
        });
        if show {
            window.defer(cx, show_focused);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_commit_and_revert() {
        let mut m = TextModel::new("Title", false);
        assert_eq!(m.cursor(), 5);
        m.select_all();
        m.replace(None, "Amina");
        assert_eq!(m.text(), "Amina");
        assert!(m.is_changed());
        // Esc goes back to the last committed text.
        m.revert();
        assert_eq!(m.text(), "Title");
        assert!(!m.is_changed());
        m.replace(None, " card");
        assert_eq!(m.commit(), "Title card");
        assert!(!m.is_changed());
        m.backspace();
        m.backspace();
        assert_eq!(m.text(), "Title ca");
        m.revert();
        assert_eq!(m.text(), "Title card", "revert returns to the commit");
    }

    #[test]
    fn caret_moves_by_graphemes_and_lines() {
        // An Arabic letter with a mark is one step, and so is an emoji with a modifier.
        let mut m = TextModel::new("aب\u{64e}👋🏽", false);
        m.move_to(0);
        m.right(false);
        assert_eq!(m.cursor(), 1);
        m.right(false);
        assert_eq!(m.cursor(), "aب\u{64e}".len());
        m.right(false);
        assert_eq!(m.cursor(), m.text().len());
        m.backspace();
        assert_eq!(m.text(), "aب\u{64e}");
        m.left(true);
        assert_eq!(m.selected_text(), "ب\u{64e}");
        m.left(false);
        assert_eq!(m.cursor(), 1);
        m.home(true);
        assert_eq!(m.selected_text(), "a");
        m.delete();
        assert_eq!(m.text(), "ب\u{64e}");

        // In a line that reads right to left, the left arrow goes on in the text.
        let mut m = TextModel::new("فاس", false);
        m.move_to(0);
        m.left(false);
        assert_eq!(m.cursor(), "ف".len());
        m.right(false);
        assert_eq!(m.cursor(), 0);
        m.select_all();
        m.left(false);
        assert_eq!(m.cursor(), m.text().len());

        let mut m = TextModel::new("Name\nRole here", true);
        m.move_to(2);
        assert!(m.vertical(true));
        assert_eq!(m.cursor(), "Name\nRo".len());
        m.end(false);
        assert_eq!(m.cursor(), m.text().len());
        assert!(m.vertical(false));
        assert_eq!(
            m.cursor(),
            "Name".len(),
            "the column is cut to the shorter line"
        );
        assert!(!m.vertical(false));
        assert_eq!(m.lines(), vec![0..4, 5..14]);
    }

    #[test]
    fn single_line_fields_flatten_breaks_and_filters_refuse() {
        let mut m = TextModel::new("", false);
        m.replace(None, "one\r\ntwo\nthree");
        assert_eq!(m.text(), "one two three");
        let mut m = TextModel::new("", true);
        m.replace(None, "one\r\ntwo");
        assert_eq!(m.text(), "one\ntwo");

        let mut name = TextModel::new("Trip", false).with_filter(|c| !"<>:\"/\\|?*".contains(c));
        name.replace(None, ": cut");
        assert_eq!(name.text(), "Trip cut");
        assert!(name.refused());
        name.replace(None, "!");
        assert!(!name.refused());

        let mut short = TextModel::new("abc", false).with_max_chars(5);
        short.replace(None, "defgh");
        assert_eq!(short.text(), "abcde");
        assert!(short.refused());
        // Replacing a selection makes room.
        short.select_all();
        short.replace(None, "vwxyz");
        assert_eq!(short.text(), "vwxyz");
        assert!(!short.refused());
        // The refusal is about the last input: it is over with the commit and with a new text.
        short.replace(None, "!");
        assert!(short.refused());
        short.commit();
        assert!(!short.refused());
        short.replace(None, "!");
        short.set_text("Title");
        assert!(!short.refused());
    }

    fn type_into(m: &mut TextModel, text: &str) {
        for c in text.graphemes(true) {
            m.replace(None, c);
        }
    }

    /// Every text an undo leaves, down to the last one.
    fn undone(m: &mut TextModel) -> Vec<String> {
        std::iter::from_fn(|| m.undo().then(|| m.text().to_string())).collect()
    }

    #[test]
    fn typing_undoes_by_words_and_comes_back() {
        let mut m = TextModel::new("", true);
        type_into(&mut m, "Day one  in\nKyoto");
        assert_eq!(undone(&mut m), ["Day one  in\n", "Day one  ", "Day ", ""]);
        assert!(!m.undo(), "nothing is left");
        assert_eq!(m.text(), "");
        assert!(m.redo() && m.redo());
        assert_eq!(m.text(), "Day one  ");
        assert_eq!(m.cursor(), m.text().len());
        // Typing on drops what was undone.
        type_into(&mut m, "!");
        assert!(!m.redo());
        assert_eq!(undone(&mut m), ["Day one  ", "Day ", ""]);
    }

    #[test]
    fn a_moved_caret_a_commit_and_a_new_text_end_the_step() {
        let mut m = TextModel::new("", false);
        type_into(&mut m, "ab");
        m.left(false);
        m.right(false);
        type_into(&mut m, "cd");
        m.commit();
        type_into(&mut m, "ef");
        assert_eq!(undone(&mut m), ["abcd", "ab", ""]);
        // Another text from the owner has nothing to do with these steps.
        m.set_text("Other");
        assert!(!m.undo() && !m.redo());
        type_into(&mut m, "s");
        m.revert();
        assert_eq!(m.text(), "Other");
        assert!(!m.undo());
    }

    #[test]
    fn erasing_undoes_by_runs_and_selections_come_back_selected() {
        let mut m = TextModel::new("Kyoto night", false);
        m.move_to(5);
        m.backspace();
        m.backspace();
        m.delete();
        m.delete();
        assert_eq!(m.text(), "Kyoight");
        // At the ends there is nothing to erase, and so nothing to undo.
        m.move_to(0);
        m.backspace();
        assert!(m.undo());
        assert_eq!((m.text(), m.cursor()), ("Kyoto night", 5));

        // A paste over a selection is one step, apart from the typing around it.
        type_into(&mut m, "!");
        m.move_to(5);
        m.select_to(0);
        m.replace(None, "Osaka, Nara");
        type_into(&mut m, "?");
        assert!(m.undo() && m.undo());
        assert_eq!((m.text(), m.selected_text()), ("Kyoto! night", "Kyoto"));
        assert_eq!(m.cursor(), 0, "the caret is back at the end it was at");
        assert!(m.redo());
        assert_eq!(m.text(), "Osaka, Nara! night");
        assert_eq!(undone(&mut m), ["Kyoto! night", "Kyoto night"]);
        // Typing over a selection starts with that selection.
        m.select_all();
        type_into(&mut m, "Uji");
        assert_eq!(undone(&mut m), ["Kyoto night"]);
    }

    #[test]
    fn what_an_input_method_composed_undoes_as_one_step() {
        let mut m = TextModel::new("Day ", false);
        for partial in ["k", "か", "かn", "かんじ"] {
            m.replace_and_mark(None, partial, None);
        }
        m.replace(None, "漢字");
        m.replace(None, " ");
        assert_eq!(undone(&mut m), ["Day 漢字", "Day "]);
        assert!(m.redo());
        assert_eq!(m.text(), "Day 漢字");

        // Undone while still composing: the composition goes, not what was there before.
        m.replace_and_mark(None, "さ", None);
        m.replace_and_mark(None, "さく", None);
        assert!(m.undo());
        assert_eq!((m.text(), m.marked_range()), ("Day 漢字", None));

        // A composition the user cancelled leaves nothing to undo.
        m.set_text("x");
        m.replace_and_mark(None, "か", None);
        m.replace_and_mark(None, "", None);
        assert!(!m.undo());

        // Accented letters come through a composition too, and group into their word.
        m.set_text("");
        type_into(&mut m, "caf");
        m.replace_and_mark(None, "´", None);
        m.replace(None, "é");
        type_into(&mut m, "s");
        assert_eq!(undone(&mut m), [""]);
    }

    #[test]
    fn undo_brings_text_back_whole_when_there_is_less_room() {
        let mut m = TextModel::new("Kyoto night", false).with_max_chars(20);
        m.select_all();
        m.replace(None, "");
        m.set_max_chars(5);
        assert!(m.undo());
        assert_eq!(m.text(), "Kyoto night");
        assert!(m.refused(), "the field says it is too long");
    }

    /// The input method composes in place: marked text replaces itself until it is committed
    /// with the final characters, and the UTF-16 offsets it uses map to the right bytes.
    #[test]
    fn ime_composition() {
        let mut m = TextModel::new("Day ", false);
        // A Japanese IME: "k", then "か", then "かn", then the final "漢".
        m.replace_and_mark(None, "k", None);
        assert_eq!(m.marked_range(), Some(4..5));
        m.replace_and_mark(None, "か", None);
        assert_eq!(m.text(), "Day か");
        assert_eq!(m.marked_range(), Some(4..4 + "か".len()));
        m.replace_and_mark(None, "かn", Some(0.."か".len()));
        assert_eq!(m.selected_range(), 4..4 + "か".len());
        m.replace(None, "漢");
        assert_eq!(m.text(), "Day 漢");
        assert_eq!(m.marked_range(), None);
        assert_eq!(m.cursor(), m.text().len());

        // UTF-16: an emoji is two units, so offsets after it differ from char counts.
        let m = TextModel::new("a👋b", false);
        assert_eq!(m.offset_to_utf16(m.text().len()), 4);
        assert_eq!(m.offset_from_utf16(3), "a👋".len());
        assert_eq!(m.range_from_utf16(&(1..3)), 1..1 + "👋".len());

        // Composition then Esc: nothing of it stays.
        let mut m = TextModel::new("x", false);
        m.replace_and_mark(None, "ش", None);
        m.revert();
        assert_eq!(m.text(), "x");
        assert_eq!(m.marked_range(), None);
        // Composition then commit (focus lost): what was composed stays.
        let mut m = TextModel::new("x", false);
        m.replace_and_mark(None, "ش", None);
        m.unmark();
        assert_eq!(m.commit(), "xش");
    }
}
