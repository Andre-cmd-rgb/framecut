//! Typing a timecode to go there: click a playhead's timecode, or *Go to timecode…*.
//!
//! The timecode turns into a text field in place. It takes `1:02:03:04`, `12:00`
//! (seconds:frames), and `+12` or `−12` (frames from here). `Enter` goes there, `Esc` or a
//! click elsewhere leaves the playhead alone. The left timecode over the timeline moves the
//! timeline's playhead; the one in the viewer moves what the viewer shows.

use fc_core::{FrameRate, Rounding};
use gpui::{
    AnyElement, AppContext, ClickEvent, Context, Entity, Focusable, IntoElement, ParentElement,
    Role, SharedString, Styled, Subscription, Window, div, prelude::*, px,
};

use crate::commands::GoToTimecode;
use crate::theme::{Theme, mono_font};
use crate::timecode::{nominal_fps, picture_timecode, timecode};
use crate::ui::action_tooltip;
use crate::ui::focus::Control;
use crate::ui::text_input::{TextInput, TextInputEvent, TextModel};
use crate::workspace::{ViewerMode, Workspace};

/// Which timecode is typed into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimecodeBox {
    /// Left of the timeline's ruler.
    Ruler,
    /// Left of the viewer's transport buttons.
    Viewer,
}

/// A timecode being typed.
pub struct TimecodeEntry {
    place: TimecodeBox,
    input: Entity<TextInput>,
    _events: Subscription,
}

/// What a typed timecode means, in frames of the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Frame(i64),
    /// That many frames from here.
    By(i64),
}

/// Reads a typed timecode. `None` when it is none, or names a frame, second or minute that
/// doesn't exist at `rate` (`0:30` at 24 fps).
fn parse(text: &str, rate: FrameRate) -> Option<Target> {
    let text = text.trim();
    if let Some(by) = text.strip_prefix('+') {
        return frames(by, rate, 1).map(Target::By);
    }
    if let Some(by) = text.strip_prefix(['-', '\u{2212}']) {
        return frames(by, rate, 1).map(|n| Target::By(-n));
    }
    frames(text, rate, 2).map(Target::Frame)
}

/// `H:M:S:F`, `M:S:F`, `S:F` or, with `least` 1, `F`, in frames. The first field may be as
/// large as it likes (`90:00` is ninety seconds).
fn frames(text: &str, rate: FrameRate, least: usize) -> Option<i64> {
    let fields: Vec<i64> = text
        .split([':', ';'])
        .map(|f| {
            let digits = !f.is_empty() && f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| f.parse().ok()).flatten()
        })
        .collect::<Option<_>>()?;
    if fields.len() < least || fields.len() > 4 {
        return None;
    }
    // From the frames up: how many of each make one of the next.
    let sizes = [nominal_fps(rate), 60, 60, i64::MAX];
    let (mut total, mut unit) = (0i64, 1i64);
    for (i, (&n, &size)) in fields.iter().rev().zip(&sizes).enumerate() {
        let first = i + 1 == fields.len();
        if !first && n >= size {
            return None;
        }
        total = total.checked_add(n.checked_mul(unit)?)?;
        unit = unit.checked_mul(if first { 1 } else { size })?;
    }
    Some(total)
}

impl Workspace {
    /// *Go to timecode…*: types into the timecode of what the viewer shows.
    pub fn go_to_timecode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let place = match self.effective_viewer() {
            ViewerMode::Timeline => TimecodeBox::Ruler,
            ViewerMode::Source => TimecodeBox::Viewer,
        };
        self.type_timecode(place, window, cx);
    }

    fn timecode_target(&self, place: TimecodeBox) -> (ViewerMode, FrameRate) {
        match place {
            TimecodeBox::Ruler => (ViewerMode::Timeline, self.rate()),
            TimecodeBox::Viewer => (self.effective_viewer(), self.viewer_rate()),
        }
    }

    fn timecode_text(&self, place: TimecodeBox) -> String {
        match self.timecode_target(place) {
            (ViewerMode::Timeline, rate) => timecode(self.playhead, rate),
            (ViewerMode::Source, rate) => picture_timecode(self.source_time, rate),
        }
    }

    fn type_timecode(&mut self, place: TimecodeBox, window: &mut Window, cx: &mut Context<Self>) {
        // The program stands still while a place in it is typed.
        self.pause_all(cx);
        let text = self.timecode_text(place);
        let input = cx.new(|cx| {
            TextInput::new(TextModel::new(text, false), window, cx)
                .with_mono()
                .named("Go to timecode")
        });
        let events = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
            this.timecode_typed(&input.clone(), event, window, cx)
        });
        input.update(cx, |i, cx| i.focus_all(window, cx));
        self.timecode_entry = Some(TimecodeEntry {
            place,
            input,
            _events: events,
        });
        cx.notify();
    }

    fn timecode_typed(
        &mut self,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(place) = self
            .timecode_entry
            .as_ref()
            .filter(|e| &e.input == input)
            .map(|e| e.place)
        else {
            return;
        };
        // Still focused: Enter or Esc. Not, or in a window that is no longer active: a click
        // elsewhere took the keyboard, and what was typed is dropped.
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        match event {
            TextInputEvent::Commit(text) if focused && window.is_window_active() => {
                let (mode, rate) = self.timecode_target(place);
                match parse(text, rate) {
                    Some(target) => {
                        self.close_timecode_entry(true, window, cx);
                        self.go_to(mode, target, cx);
                    }
                    None => input.update(cx, |i, cx| i.set_invalid(true, cx)),
                }
            }
            TextInputEvent::Commit(_) | TextInputEvent::Cancel => {
                self.close_timecode_entry(focused, window, cx)
            }
            TextInputEvent::Changed => input.update(cx, |i, cx| i.set_invalid(false, cx)),
            TextInputEvent::Step(_) => {}
        }
    }

    fn close_timecode_entry(&mut self, refocus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.timecode_entry.take().is_some() {
            if refocus {
                window.focus(&self.editor_focus, cx);
            }
            cx.notify();
        }
    }

    fn go_to(&mut self, mode: ViewerMode, target: Target, cx: &mut Context<Self>) {
        let time = match (mode, target) {
            (ViewerMode::Source, Target::Frame(n)) => self.source_transport.grid().numbered(n),
            (ViewerMode::Source, Target::By(n)) => {
                self.source_transport.grid().step(self.source_time, n)
            }
            (ViewerMode::Timeline, target) => {
                let rate = self.rate();
                let here = rate.frame_at(self.playhead, Rounding::Down);
                let last = rate.frame_at(self.sequence().duration(), Rounding::Up) - 1;
                let frame = match target {
                    Target::Frame(n) => n,
                    Target::By(n) => here.saturating_add(n),
                };
                rate.time_of_frame(frame.min(last).max(0))
            }
        };
        match mode {
            ViewerMode::Source => self.seek_source(time, cx),
            ViewerMode::Timeline => {
                self.seek_timeline(time, cx);
                self.reveal_playhead();
            }
        }
    }

    /// The timecode of `place`, or the field it is typed into. `size`: the text's.
    pub fn render_timecode(
        &self,
        place: TimecodeBox,
        size: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(e) = self.timecode_entry.as_ref().filter(|e| e.place == place) {
            return div()
                .w(px(WIDTH))
                .flex_none()
                .child(e.input.clone())
                .into_any_element();
        }
        let text: SharedString = self.timecode_text(place).into();
        let what = match self.timecode_target(place).0 {
            ViewerMode::Timeline => "Playhead",
            ViewerMode::Source => "Clip position",
        };
        let hover = theme.hover;
        div()
            .id(match place {
                TimecodeBox::Ruler => "timecode-ruler",
                TimecodeBox::Viewer => "timecode-viewer",
            })
            .control(
                Role::Button,
                format!("{what} {text}. Type a timecode to go to"),
                theme.accent_text,
            )
            .flex_none()
            // The text stays where it was; only the hover box reaches past it.
            .px(px(4.))
            .ml(px(-4.))
            .rounded(px(3.))
            .font(mono_font())
            .text_size(px(size))
            .text_color(theme.accent_text)
            .whitespace_nowrap()
            .cursor_text()
            .hover(move |s| s.bg(hover))
            .child(text)
            .tooltip(action_tooltip::<GoToTimecode>(self.is_mac(cx)))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.type_timecode(place, window, cx)
            }))
            .into_any_element()
    }
}

/// The field, wide enough for `00:00:00:00` with its padding.
const WIDTH: f32 = 96.0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_timecodes_and_offsets() {
        let r = FrameRate::FPS_24;
        let at = |n| Some(Target::Frame(n));
        assert_eq!(parse("1:02:03:04", r), at(((62 * 60) + 3) * 24 + 4));
        assert_eq!(parse("12:00", r), at(12 * 24));
        assert_eq!(parse(" 00:00:07;12 ", r), at(7 * 24 + 12));
        assert_eq!(parse("1:00:00", r), at(60 * 24));
        // The first field may run over: ninety seconds.
        assert_eq!(parse("90:00", r), at(90 * 24));
        assert_eq!(parse("+12", r), Some(Target::By(12)));
        assert_eq!(parse("+120", r), Some(Target::By(120)));
        assert_eq!(parse("-12", r), Some(Target::By(-12)));
        assert_eq!(parse("\u{2212}12", r), Some(Target::By(-12)));
        assert_eq!(parse("+1:12", r), Some(Target::By(36)));
        // Every timecode the app shows reads back, at fractional rates too.
        for rate in [
            r,
            FrameRate::new(24_000, 1001),
            FrameRate::new(60_000, 1001),
        ] {
            for n in [0, 1, 23, 24, 1439, 1440, 86_399, 86_400, 200_001] {
                let shown = crate::timecode::timecode_of_frame(n, rate);
                assert_eq!(parse(&shown, rate), at(n), "{shown}");
            }
        }
    }

    #[test]
    fn refuses_what_is_no_timecode() {
        let r = FrameRate::FPS_24;
        for text in [
            "",
            " ",
            "12",
            "abc",
            "1:",
            ":12",
            "1::2",
            "0:24",
            "1:60:00",
            "1:60:00:00",
            "1:2:3:4:5",
            "+",
            "-",
            "+-3",
            "1.5:00",
            "9999999999:00",
            "+x",
        ] {
            assert_eq!(parse(text, r), None, "{text:?}");
        }
        // Twenty-four frames a second have no frame 24; sixty do.
        assert_eq!(parse("0:24", FrameRate::FPS_60), Some(Target::Frame(24)));
    }
}
