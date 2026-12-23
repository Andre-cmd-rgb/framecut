//! Editing a title or a solid color in the inspector: which clip the text fields belong to,
//! the change still being typed, and what each control does to the title. The controls are
//! drawn in `ui/title_tab.rs`.
//!
//! While someone types, the title as typed so far shows everywhere it will once it is
//! committed ([`crate::live_edit`]); `Enter`, a click elsewhere or any other command commits
//! it as one undo step, `Esc` takes it back. Autosave writes it into the recovery copy
//! meanwhile ([`Workspace::typing_changed`]).

use fc_catalog::DaySource;
use fc_core::ClipId;
use fc_timeline::{Edit, Generator, Sequence};
use fc_titles::{
    Align, Backing, Color, FadeCurve, MAX_TEXT_CHARS, SafeArea, Shadow, Template, TitleLine,
    TitleSpec,
};
use gpui::{Context, Entity, Focusable, Pixels, Point, Subscription, Window, prelude::*};

use crate::titles::{self, Title};
use crate::ui::text_input::{TextInput, TextInputEvent, TextModel};
use crate::ui::value_field::ValueSpec;
use crate::workspace::{InspectorTab, Page, Workspace};

/// The colors offered as swatches: whites, black, and the accents that read on footage.
pub const SWATCHES: [Color; 8] = [
    Color::WHITE,
    Color::rgb(0xf4, 0xef, 0xe6),
    Color::rgb(0xc9, 0xcc, 0xd1),
    Color::BLACK,
    Color::rgb(0xff, 0xb1, 0x2d),
    Color::rgb(0xe5, 0x48, 0x4d),
    Color::rgb(0x6f, 0xb5, 0x9e),
    Color::rgb(0x5b, 0x8d, 0xef),
];

/// Text sizes are shown in percent of the frame height.
const MIN_SIZE: f64 = 1.0;
const MAX_SIZE: f64 = 25.0;

/// Rows shown even while their line is empty: every template has two.
const MIN_ROWS: usize = 2;

/// What a row of the title is called.
pub fn row_label(template: &Template, row: usize) -> String {
    let named = match template {
        Template::CenteredTitle | Template::Unknown(_) => ["Title", "Subtitle"],
        Template::LowerThird => ["Name", "Role"],
        Template::PlaceAndDate => ["Place", "Date"],
    };
    named
        .get(row)
        .map_or_else(|| format!("Line {}", row + 1), |l| (*l).to_string())
}

pub fn row_count(spec: &TitleSpec) -> usize {
    spec.lines.len().max(MIN_ROWS)
}

fn row_text(spec: &TitleSpec, row: usize) -> &str {
    spec.lines.get(row).map_or("", |l| &l.text)
}

/// The title with `text` in `row`. Lines come with their first character; empty ones at the
/// end go again.
pub fn with_text(spec: &TitleSpec, row: usize, text: &str) -> TitleSpec {
    let mut spec = spec.clone();
    if row >= spec.lines.len() {
        if text.is_empty() {
            return spec;
        }
        spec.lines.resize_with(row + 1, TitleLine::default);
    }
    spec.lines[row].text = text.to_string();
    if text.is_empty() {
        while spec.lines.len() > 1 && spec.lines.last().is_some_and(|l| l.text.is_empty()) {
            spec.lines.pop();
        }
    }
    spec
}

/// Characters `row` may hold: a title shows only so many in all its lines together.
fn room_for(spec: &TitleSpec, row: usize) -> usize {
    let others: usize = spec
        .lines
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != row)
        .map(|(_, l)| l.text.chars().count())
        .sum();
    MAX_TEXT_CHARS.saturating_sub(others)
}

/// The title in another template: its text and everything chosen by hand stay, the box and
/// the shadow become the template's.
pub fn with_template(spec: &TitleSpec, template: Template) -> TitleSpec {
    if spec.template == template {
        return spec.clone();
    }
    let fresh = TitleSpec::new(template, [""]);
    TitleSpec {
        template: fresh.template,
        backing: fresh.backing,
        shadow: fresh.shadow,
        ..spec.clone()
    }
}

/// A size as its field shows it: percent of the frame height, one decimal.
fn percent(size: f32) -> f64 {
    (f64::from(size) * 1000.0).round() / 10.0
}

/// The size of `row` in percent, with the template's as the default. `None` while the row has
/// no text.
pub fn row_size(spec: &TitleSpec, row: usize) -> Option<(ValueSpec, f64)> {
    let line = spec.lines.get(row)?;
    let default = percent(spec.template.line_defaults(row).size);
    let range = ValueSpec {
        default,
        min: MIN_SIZE,
        max: MAX_SIZE,
        step: 0.1,
        fine: 0.1,
    };
    let own = line.size.filter(|s| s.is_finite()).map(percent);
    Some((range, own.unwrap_or(default)))
}

/// The title with `row` at `value` percent; the template's own size is not written down, so
/// the line follows another template.
pub fn with_size(spec: &TitleSpec, row: usize, value: f64) -> TitleSpec {
    let mut spec = spec.clone();
    if let Some((range, _)) = row_size(&spec, row) {
        let value = range.clamp(value);
        spec.lines[row].size = (!range.is_default(value)).then_some((value / 100.0) as f32);
    }
    spec
}

/// The weight all lines share: `Some(None)` is the template's own, `None` no common one.
pub fn weight(spec: &TitleSpec) -> Option<Option<u16>> {
    let mut weights = spec.lines.iter().map(|l| l.weight);
    let first = weights.next().unwrap_or_default();
    weights.all(|w| w == first).then_some(first)
}

fn with_weight(spec: &TitleSpec, weight: Option<u16>) -> TitleSpec {
    let mut spec = spec.clone();
    for line in &mut spec.lines {
        line.weight = weight;
    }
    spec
}

/// The title in `color`, all of it: a line can have a color of its own only in a title made
/// elsewhere, and choosing one here is choosing it for the title.
pub fn with_color(spec: &TitleSpec, color: Color) -> TitleSpec {
    let mut spec = spec.clone();
    spec.color = color;
    for line in &mut spec.lines {
        line.color = None;
    }
    spec
}

/// One choice made with a button of the Title tab.
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    /// Text for the first line of a place-and-date title.
    Place(String),
    Template(Template),
    Color(Color),
    Align(Option<Align>),
    Weight(Option<u16>),
    Box(bool),
    Shadow(bool),
    Margins(SafeArea),
    Curve(FadeCurve),
}

impl Choice {
    pub fn apply(&self, spec: &TitleSpec) -> TitleSpec {
        let mut next = spec.clone();
        match self {
            Choice::Place(text) => return with_text(spec, 0, text),
            Choice::Template(t) => return with_template(spec, t.clone()),
            Choice::Color(c) => return with_color(spec, *c),
            Choice::Weight(w) => return with_weight(spec, *w),
            Choice::Align(a) => next.align = *a,
            Choice::Box(on) if *on == spec.backing.is_some() => {}
            Choice::Box(on) => next.backing = on.then(Backing::default),
            Choice::Shadow(on) if *on == spec.shadow.is_some() => {}
            Choice::Shadow(on) => next.shadow = on.then(Shadow::default),
            Choice::Margins(area) => next.safe_area = *area,
            Choice::Curve(curve) => next.fade_curve = *curve,
        }
        next
    }
}

/// Reads a color as people type it: `#1A1A1A`, `1a1a1a` or `#fff`.
fn parse_color(text: &str) -> Option<Color> {
    Color::from_hex(text.trim())
}

/// What the fields edit now.
#[derive(Debug, Clone, PartialEq)]
enum Editing {
    Title(Box<TitleSpec>),
    Color(Color),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Row(usize),
    Color,
}

struct Input {
    view: Entity<TextInput>,
    _events: Subscription,
    _focus: Option<Subscription>,
}

/// The inspector's text fields for the selected title or color.
#[derive(Default)]
pub struct TitleEditor {
    /// The clip the fields belong to.
    clip: Option<ClipId>,
    rows: Vec<Input>,
    color: Option<Input>,
    /// What is typed but not committed.
    draft: Option<Generator>,
    /// Give this row the keyboard once it is there.
    focus: Option<usize>,
    /// Bumped with every change of the above, for the cached inspector.
    rev: u64,
}

impl TitleEditor {
    pub fn key(&self) -> u64 {
        self.rev
    }

    /// Text fields shown.
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    pub fn row_input(&self, row: usize) -> Option<&Entity<TextInput>> {
        self.rows.get(row).map(|i| &i.view)
    }

    pub fn color_input(&self) -> Option<&Entity<TextInput>> {
        self.color.as_ref().map(|i| &i.view)
    }

    /// The first text field takes the keyboard, all of its text selected.
    pub fn focus_text(&mut self) {
        self.focus = Some(0);
    }

    fn inputs(&self) -> impl Iterator<Item = &Entity<TextInput>> {
        self.rows.iter().chain(&self.color).map(|i| &i.view)
    }
}

/// The generator of `clip` when its track can be changed.
fn open_generator(seq: &Sequence, clip: ClipId) -> Option<&Generator> {
    let locked = seq.track_of(clip).is_none_or(|t| t.flags().locked);
    seq.clip(clip)?.generator.as_ref().filter(|_| !locked)
}

impl Workspace {
    /// The clip whose text or color the inspector edits now, when its fields show.
    fn editing(&self) -> Option<(ClipId, Editing)> {
        if self.page != Page::Edit || !self.layout.inspector_open {
            return None;
        }
        let clip = self.selection.first_clip()?;
        let generator = open_generator(self.sequence(), clip)?;
        let shown = self.shown_generator(clip).unwrap_or(generator);
        let editing = match self.inspector_tab {
            InspectorTab::Title => match titles::read_title(shown)? {
                Title::Editable(spec) => Editing::Title(spec),
                Title::Newer | Title::Unreadable => return None,
            },
            InspectorTab::Cut => Editing::Color(titles::solid_color(shown)?),
            InspectorTab::Color | InspectorTab::Audio => return None,
        };
        Some((clip, editing))
    }

    /// The generator of `clip` as typed so far, else the project's.
    pub(crate) fn shown_generator(&self, clip: ClipId) -> Option<&Generator> {
        match &self.title.draft {
            Some(draft) if self.title.clip == Some(clip) => Some(draft),
            _ => self.sequence().clip(clip)?.generator.as_ref(),
        }
    }

    /// The title being edited, as typed so far.
    pub(crate) fn shown_title(&self) -> Option<(ClipId, TitleSpec)> {
        let clip = self.selection.first_clip()?;
        match titles::read_title(self.shown_generator(clip)?)? {
            Title::Editable(spec) => Some((clip, *spec)),
            Title::Newer | Title::Unreadable => None,
        }
    }

    /// Matches the fields to the selection and to changes made elsewhere (undo, a refill).
    /// Called once per drawn frame, before the panels.
    pub(crate) fn sync_title_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rev = self.title.rev;
        self.sync_fields(window, cx);
        if self.title.rev != rev {
            // The cached inspector was asked about this frame before it began: it looks again.
            let this = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                let _ = this.update(cx, |_, cx| cx.notify());
            });
        }
    }

    fn sync_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut editing = self.editing();
        if editing.as_ref().map(|(clip, _)| *clip) != self.title.clip && self.title.draft.is_some()
        {
            // The selection moved on: what was typed is kept.
            self.commit_title_draft(cx);
            editing = self.editing();
        }
        let Some((clip, editing)) = editing else {
            if self.title.clip.is_some() {
                self.drop_title_fields();
            }
            self.title.focus = None;
            return;
        };
        if self.title.clip != Some(clip) {
            let focus = self.title.focus;
            self.drop_title_fields();
            self.title.clip = Some(clip);
            self.title.focus = focus;
        }
        // The project changed under the typing without an edit (media came back): it shows
        // again.
        if !self.live.is_shown()
            && let Some(generator) = self.title.draft.clone()
        {
            self.show_live(Some(Edit::SetGenerator { clip, generator }), cx);
        }
        match editing {
            Editing::Title(spec) => self.sync_title(&spec, window, cx),
            Editing::Color(color) => {
                self.title.rows.clear();
                self.sync_color(color, window, cx);
            }
        }
        // The fields are drawn with this frame and take the keyboard after it.
        if let Some(row) = self.title.focus.take()
            && let Some(input) = self.title.row_input(row).cloned()
        {
            window.defer(cx, move |window, cx| {
                input.update(cx, |i, cx| i.focus_all(window, cx));
            });
        }
    }

    pub(crate) fn drop_title_fields(&mut self) {
        self.title = TitleEditor {
            rev: self.title.rev + 1,
            ..TitleEditor::default()
        };
    }

    fn sync_title(&mut self, spec: &TitleSpec, window: &mut Window, cx: &mut Context<Self>) {
        let rows = row_count(spec);
        // A row being typed into stays, also when its line was just emptied.
        let last_typed = self
            .title
            .rows
            .iter()
            .rposition(|i| i.view.read(cx).focus_handle(cx).is_focused(window));
        let rows = rows.max(last_typed.map_or(0, |i| i + 1));
        if self.title.rows.len() != rows {
            self.title.rev += 1;
            self.title.rows.truncate(rows);
        }
        for row in self.title.rows.len()..rows {
            let model = TextModel::new(row_text(spec, row), true);
            let input = self.title_input(Field::Row(row), model, window, cx);
            self.title.rows.push(input);
        }
        for (row, input) in self.title.rows.iter().enumerate() {
            let text = row_text(spec, row);
            let room = room_for(spec, row);
            let placeholder = match spec.template {
                Template::PlaceAndDate => row_label(&spec.template, row),
                _ => String::new(),
            };
            let name = row_label(&spec.template, row);
            input.view.update(cx, |i, cx| {
                i.set_name(name);
                i.model.set_max_chars(room);
                i.set_placeholder(placeholder, cx);
                if i.text() != text {
                    i.model.set_text(text);
                    cx.notify();
                }
            });
        }
        self.sync_color(spec.color, window, cx);
    }

    fn sync_color(&mut self, color: Color, window: &mut Window, cx: &mut Context<Self>) {
        let text = titles::hex(color);
        let Some(input) = self.title.color_input().cloned() else {
            let model = TextModel::new(text, false)
                .with_max_chars(7)
                .with_filter(|c| c == '#' || c.is_ascii_hexdigit());
            let input = self.title_input(Field::Color, model, window, cx);
            self.title.color = Some(input);
            self.title.rev += 1;
            return;
        };
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        input.update(cx, |i, cx| {
            // `#fff` stays as typed until it is committed.
            let typing = focused && (i.model.is_changed() || i.is_invalid());
            if i.text() != text && !typing {
                i.model.set_text(text);
                i.set_invalid(false, cx);
                cx.notify();
            }
        });
    }

    fn title_input(
        &mut self,
        field: Field,
        model: TextModel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Input {
        let view = cx.new(|cx| {
            let input = TextInput::new(model, window, cx);
            match field {
                Field::Row(_) => input,
                Field::Color => input.with_mono().named("Color, as a hex code"),
            }
        });
        let events = cx.subscribe_in(&view, window, move |this, input, event, window, cx| {
            this.title_input_event(field, input, event, window, cx)
        });
        // Clicked or tabbed into: the title comes on screen for its text to be seen.
        let focus = matches!(field, Field::Row(_)).then(|| {
            let handle = view.read(cx).focus_handle(cx);
            cx.on_focus(&handle, window, |_, window, cx| {
                // Heard while a frame is drawn, when a change isn't drawn with the next one.
                cx.defer_in(window, |this, _, cx| {
                    if let Some(clip) = this.title.clip {
                        this.show_typed_title(clip, cx);
                    }
                });
            })
        });
        Input {
            view,
            _events: events,
            _focus: focus,
        }
    }

    fn title_input_event(
        &mut self,
        field: Field,
        input: &Entity<TextInput>,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Still focused: Enter or Esc. Not: a click elsewhere took the keyboard.
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        match event {
            TextInputEvent::Changed => {
                let text = input.read(cx).text().to_string();
                input.update(cx, |i, cx| i.set_invalid(false, cx));
                let draft = self.typed(field, &text);
                self.set_title_draft(draft, cx);
            }
            TextInputEvent::Commit(text) => {
                let typed = self.typed(field, text);
                if typed.is_none() && field == Field::Color && focused {
                    // Not a color: say so with the border and keep the field.
                    input.update(cx, |i, cx| i.set_invalid(true, cx));
                    return;
                }
                self.set_title_draft(typed, cx);
                self.commit_title_draft(cx);
                if focused {
                    match field {
                        Field::Row(row) if row + 1 < self.title.rows.len() => {
                            self.title.focus = Some(row + 1);
                        }
                        _ => window.focus(&self.editor_focus, cx),
                    }
                }
                cx.notify();
            }
            TextInputEvent::Cancel => {
                self.set_title_draft(None, cx);
                input.update(cx, |i, cx| i.set_invalid(false, cx));
                if focused {
                    window.focus(&self.editor_focus, cx);
                }
                cx.notify();
            }
            TextInputEvent::Step(_) => {}
        }
    }

    /// The generator with `text` typed into `field`, or `None` when it says no color.
    fn typed(&self, field: Field, text: &str) -> Option<Generator> {
        let clip = self.title.clip?;
        let committed = self.sequence().clip(clip)?.generator.as_ref()?;
        if titles::solid_color(committed).is_some() {
            return Some(titles::solid_generator(parse_color(text)?));
        }
        let Title::Editable(spec) = titles::read_title(committed)? else {
            return None;
        };
        Some(titles::title_generator(&match field {
            Field::Row(row) => with_text(&spec, row, text),
            Field::Color => with_color(&spec, parse_color(text)?),
        }))
    }

    /// Shows `draft` as the clip's text or color until it is committed; `None` shows the
    /// project's again.
    fn set_title_draft(&mut self, draft: Option<Generator>, cx: &mut Context<Self>) {
        let Some(clip) = self.title.clip else {
            return;
        };
        let committed = self
            .sequence()
            .clip(clip)
            .and_then(|c| c.generator.as_ref());
        let draft = draft.filter(|d| !same_content(d, committed));
        if self.title.draft == draft {
            return;
        }
        self.title.rev += 1;
        let edit = draft
            .clone()
            .map(|generator| Edit::SetGenerator { clip, generator });
        self.title.draft = draft;
        match edit {
            Some(edit) => self.show_live(Some(edit), cx),
            None => {
                self.finish_live(None, cx);
            }
        }
        self.typing_changed(self.title.draft.is_some(), cx);
    }

    /// The edit that commits what is typed so far.
    pub(crate) fn typed_edit(&self) -> Option<Edit> {
        let (clip, generator) = (self.title.clip?, self.title.draft.clone()?);
        Some(Edit::SetGenerator { clip, generator })
    }

    /// Makes what is typed so far one undo step, and what a held key changes. Saving, undoing
    /// and every other change to the project do this first, so nothing is left out or lost.
    pub(crate) fn commit_title_draft(&mut self, cx: &mut Context<Self>) {
        self.end_key_steps(cx);
        let Some(generator) = self.title.draft.take() else {
            return;
        };
        self.title.rev += 1;
        let inputs: Vec<_> = self.title.inputs().cloned().collect();
        for input in inputs {
            input.update(cx, |i, _| {
                i.model.commit();
            });
        }
        if let Some(clip) = self.title.clip
            && self.sequence().clip(clip).is_some()
        {
            self.finish_live(Some(Edit::SetGenerator { clip, generator }), cx);
        }
        self.typing_changed(false, cx);
    }

    /// A mouse button went down at `at`: anywhere but in the field being typed into, that
    /// ends the typing before the click does its own work.
    pub(crate) fn end_typing_unless_at(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.title.draft.is_some() && !self.title.inputs().any(|i| i.read(cx).contains(at)) {
            self.commit_title_draft(cx);
        }
    }

    /// Changes the clip's text style or color as one undo step, together with what is typed.
    fn set_generator(&mut self, clip: ClipId, generator: Generator, cx: &mut Context<Self>) {
        if self.title.clip == Some(clip) {
            self.set_title_draft(Some(generator), cx);
            self.commit_title_draft(cx);
        }
    }

    pub(crate) fn choose_for_title(&mut self, choice: &Choice, cx: &mut Context<Self>) {
        if let Some((clip, spec)) = self.shown_title() {
            self.set_generator(clip, titles::title_generator(&choice.apply(&spec)), cx);
        }
    }

    /// A swatch: the color of the title, or of the solid color clip.
    pub(crate) fn choose_color(&mut self, color: Color, cx: &mut Context<Self>) {
        let Some(clip) = self.selection.first_clip() else {
            return;
        };
        match self.shown_generator(clip).and_then(titles::solid_color) {
            Some(_) => self.set_generator(clip, titles::solid_generator(color), cx),
            None => self.choose_for_title(&Choice::Color(color), cx),
        }
    }

    pub(crate) fn title_row_label(&self, row: usize) -> Option<String> {
        Some(row_label(&self.shown_title()?.1.template, row))
    }

    /// The text size of `row`, in percent of the frame height.
    pub(crate) fn title_size(&self, row: usize) -> Option<(ValueSpec, f64)> {
        row_size(&self.shown_title()?.1, row)
    }

    pub(crate) fn preview_title_size(&mut self, row: usize, value: f64, cx: &mut Context<Self>) {
        if let Some((_, spec)) = self.shown_title() {
            let next = titles::title_generator(&with_size(&spec, row, value));
            self.set_title_draft(Some(next), cx);
        }
    }

    pub(crate) fn set_title_size(&mut self, row: usize, value: f64, cx: &mut Context<Self>) {
        self.preview_title_size(row, value, cx);
        self.commit_title_draft(cx);
    }

    /// Drops what is previewed but not committed.
    pub(crate) fn drop_title_draft(&mut self, cx: &mut Context<Self>) {
        self.set_title_draft(None, cx);
    }

    /// `Enter` or a double click on a title: its first text field, ready to be typed over.
    pub fn edit_title_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = self.selection.first_clip() else {
            self.show_message("Select a title to edit its text", false, cx);
            return;
        };
        let seq = self.sequence();
        let Some(title) = seq
            .clip(clip)
            .and_then(|c| titles::read_title(c.generator.as_ref()?))
        else {
            self.show_message("Select a title to edit its text", false, cx);
            return;
        };
        if self.page != Page::Edit {
            self.set_page(Page::Edit, window, cx);
        }
        if !self.layout.inspector_open {
            self.layout.inspector_open = true;
            self.save_settings();
        }
        self.inspector_tab = InspectorTab::Title;
        // A title this build can't edit, or on a locked track, says so in the tab.
        if matches!(title, Title::Editable(_)) {
            self.title.focus_text();
        }
        cx.notify();
    }

    /// Fills the place and the date again from the clip underneath, where they are empty or
    /// still what an earlier fill wrote.
    pub fn refill_title(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some((clip, mut spec)) = self
            .shown_title()
            .filter(|(_, s)| s.template == Template::PlaceAndDate)
        else {
            self.show_message(
                "Select a place and date title to fill it from the clip underneath",
                false,
                cx,
            );
            return;
        };
        let Some((start, track)) = self.title_place(clip) else {
            return;
        };
        let fill = self.title_fill(Some(clip), Some(track), start);
        if titles::refill(&mut spec, &fill) {
            self.commit_title_draft(cx);
            let generator = titles::title_generator(&spec);
            self.apply_edit(Edit::SetGenerator { clip, generator }, cx);
            return;
        }
        let why = self.date_note(clip, &spec).unwrap_or_else(|| {
            "Nothing to fill: the text is up to date, or was typed by hand".to_string()
        });
        self.show_message(why, false, cx);
    }

    fn title_place(&self, clip: ClipId) -> Option<(fc_core::Time, fc_core::TrackId)> {
        let seq = self.sequence();
        Some((seq.clip(clip)?.timeline_start, seq.track_of(clip)?.id()))
    }

    /// Where the clip under a place-and-date title was recorded, as text for its place, unless
    /// the place says so already.
    pub(crate) fn recorded_at(&self, clip: ClipId, spec: &TitleSpec) -> Option<String> {
        let (start, track) = self.title_place(clip)?;
        let under = titles::clip_under(self.sequence(), Some(track), start)?;
        let location = self.library.catalog.get(under.media)?.location()?;
        Some(titles::coordinates_text(location)).filter(|text| text != row_text(spec, 0))
    }

    /// What to know about the date of a place-and-date title: why there is none, or that it
    /// may be a day off.
    pub(crate) fn date_note(&self, clip: ClipId, spec: &TitleSpec) -> Option<String> {
        let date = row_text(spec, 1);
        let (start, track) = self.title_place(clip)?;
        let Some(under) = titles::clip_under(self.sequence(), Some(track), start) else {
            return date
                .is_empty()
                .then(|| "There is no clip underneath to take the date from.".to_string());
        };
        let entry = self.library.catalog.get(under.media);
        let Some(day) = entry.and_then(|e| e.recording_date()) else {
            return date
                .is_empty()
                .then(|| format!("{} has no recording date.", self.clip_name(under)));
        };
        let from_utc = entry.is_some_and(|e| {
            e.overrides.recording_day.is_none()
                && matches!(
                    e.recorded.as_ref().map(|r| &r.source),
                    Some(DaySource::UtcTag { .. })
                )
        });
        (from_utc && date == titles::date_text(day))
            .then(|| "From a UTC time stamp: the local day may differ.".to_string())
    }
}

/// Whether `a` says the same as the clip's own generator. Titles are compared as they are
/// read, so fields the project file leaves out don't count as a change.
fn same_content(a: &Generator, committed: Option<&Generator>) -> bool {
    let Some(b) = committed else {
        return false;
    };
    match (titles::read_title(a), titles::read_title(b)) {
        (Some(Title::Editable(a)), Some(Title::Editable(b))) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower_third() -> TitleSpec {
        TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide"])
    }

    fn texts(spec: &TitleSpec) -> Vec<&str> {
        spec.lines.iter().map(|l| l.text.as_str()).collect()
    }

    #[test]
    fn lines_come_with_text_and_go_without() {
        let one = TitleSpec::new(Template::CenteredTitle, ["Morocco"]);
        assert_eq!(
            row_count(&one),
            2,
            "the subtitle's row is there to type into"
        );
        assert_eq!(with_text(&one, 1, ""), one);
        let two = with_text(&one, 1, "June\n2026");
        assert_eq!(texts(&two), ["Morocco", "June\n2026"]);
        assert_eq!(texts(&with_text(&two, 1, "")), ["Morocco"]);
        // The first line stays, also empty: the second has its own style.
        assert_eq!(texts(&with_text(&two, 0, "")), ["", "June\n2026"]);
        assert_eq!(texts(&with_text(&one, 0, "")), [""]);
        // A title with more lines keeps them, and an emptied one in the middle too.
        let three = with_text(&two, 2, "Spring");
        assert_eq!(row_count(&three), 3);
        assert_eq!(texts(&with_text(&three, 1, "")), ["Morocco", "", "Spring"]);
        assert_eq!(row_label(&three.template, 2), "Line 3");
        assert_eq!(row_label(&Template::LowerThird, 1), "Role");
    }

    #[test]
    fn all_lines_share_the_character_limit() {
        let spec = with_text(&lower_third(), 1, &"x".repeat(100));
        assert_eq!(room_for(&spec, 0), MAX_TEXT_CHARS - 100);
        assert_eq!(room_for(&spec, 1), MAX_TEXT_CHARS - 12);
        let full = with_text(&spec, 1, &"x".repeat(MAX_TEXT_CHARS + 5));
        assert_eq!(room_for(&full, 0), 0);
    }

    #[test]
    fn a_template_brings_its_box_and_keeps_the_rest() {
        let mut spec = with_size(&lower_third(), 0, 6.0);
        spec.color = SWATCHES[4];
        spec.align = Some(Align::Right);
        spec.fade_curve = FadeCurve::Smooth;
        spec.fade_in = fc_core::Time::from_secs_int(2);
        let title = with_template(&spec, Template::CenteredTitle);
        assert!(title.backing.is_none() && title.shadow.is_some());
        assert_eq!(title.lines, spec.lines);
        assert_eq!(
            (title.color, title.align, title.fade_in, title.fade_curve),
            (spec.color, spec.align, spec.fade_in, spec.fade_curve)
        );
        let back = with_template(&title, Template::LowerThird);
        assert!(back.backing.is_some() && back.shadow.is_none());
        // Choosing the template it has changes nothing, also a box switched off by hand.
        let bare = Choice::Box(false).apply(&spec);
        assert_eq!(with_template(&bare, Template::LowerThird), bare);
    }

    /// The coordinates offered for the place replace it alone, and count as typed by hand:
    /// filling the title again leaves them.
    #[test]
    fn a_place_from_the_coordinates_stays() {
        let fill = |place: &str| titles::Fill {
            place: Some(place.into()),
            date: Some("10 June 2026".into()),
        };
        let spec = titles::new_title(Template::PlaceAndDate, &fill("Marrakech"));
        let place = "31.51\u{b0} N, 9.76\u{b0} W";
        let mut used = Choice::Place(place.into()).apply(&spec);
        assert_eq!(texts(&used), [place, "10 June 2026"]);
        titles::refill(&mut used, &fill("Essaouira"));
        assert_eq!(texts(&used), [place, "10 June 2026"]);
        let empty = titles::new_title(Template::PlaceAndDate, &titles::Fill::default());
        assert_eq!(
            row_text(&Choice::Place(place.into()).apply(&empty), 0),
            place
        );
    }

    #[test]
    fn sizes_are_percent_of_the_frame_height() {
        let spec = lower_third();
        let (range, value) = row_size(&spec, 0).unwrap();
        assert_eq!((range.default, value), (4.4, 4.4));
        assert_eq!(row_size(&spec, 2), None);
        let big = with_size(&spec, 0, 5.2);
        assert_eq!(big.lines[0].size, Some(0.052));
        assert_eq!(row_size(&big, 0).unwrap().1, 5.2);
        assert_eq!(
            with_size(&big, 0, 4.4),
            spec,
            "the template's is not written"
        );
        assert_eq!(with_size(&spec, 0, 90.0).lines[0].size, Some(0.25));
        assert_eq!(with_size(&spec, 0, 0.0).lines[0].size, Some(0.01));
        assert_eq!(with_size(&spec, 7, 5.0), spec);
        // Every step of the field is a different size, and reads back as itself.
        for step in 10..=250 {
            let percent = f64::from(step) / 10.0;
            let spec = with_size(&spec, 1, percent);
            assert_eq!(row_size(&spec, 1).unwrap().1, percent);
        }
    }

    #[test]
    fn weight_and_color_are_the_whole_titles() {
        let spec = lower_third();
        assert_eq!(weight(&spec), Some(None));
        let bold = Choice::Weight(Some(700)).apply(&spec);
        assert_eq!(weight(&bold), Some(Some(700)));
        assert_eq!(Choice::Weight(None).apply(&bold), spec);
        let mut mixed = spec.clone();
        mixed.lines[1].weight = Some(500);
        assert_eq!(weight(&mixed), None);
        // A line with a color of its own takes the chosen one too.
        mixed.lines[1].color = Some(Color::BLACK);
        let red = Choice::Color(SWATCHES[5]).apply(&mixed);
        assert_eq!(red.color, SWATCHES[5]);
        assert!(red.lines.iter().all(|l| l.color.is_none()));
    }

    /// A box made elsewhere with its own padding is not replaced by switching on what is on.
    #[test]
    fn switches_only_change_what_they_switch() {
        let mut spec = lower_third();
        spec.backing.as_mut().unwrap().padding_x = 1.25;
        assert_eq!(Choice::Box(true).apply(&spec), spec);
        let off = Choice::Box(false).apply(&spec);
        assert_eq!(off.backing, None);
        assert_eq!(
            Choice::Box(true).apply(&off).backing,
            Some(Backing::default())
        );
        assert_eq!(
            Choice::Shadow(true).apply(&spec).shadow,
            Some(Shadow::default())
        );
    }

    #[test]
    fn colors_as_people_type_them() {
        assert_eq!(parse_color(" #6FB59E "), Some(SWATCHES[6]));
        assert_eq!(parse_color("fff"), Some(Color::WHITE));
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color(""), None);
    }

    /// Typing a title back to what it was leaves nothing to commit, whatever the project
    /// file left out.
    #[test]
    fn a_title_typed_back_is_no_change() {
        let stored = Generator::title(
            fc_titles::FORMAT_VERSION,
            serde_json::json!({"version": 1, "template": "lower_third", "lines": [{"text": "Amina"}]}),
        );
        let Some(Title::Editable(spec)) = titles::read_title(&stored) else {
            panic!("editable");
        };
        let typed = titles::title_generator(&with_text(&spec, 0, "Amina"));
        assert_ne!(typed, stored);
        assert!(same_content(&typed, Some(&stored)));
        let other = titles::title_generator(&with_text(&spec, 0, "Amin"));
        assert!(!same_content(&other, Some(&stored)));
        let red = titles::solid_generator(SWATCHES[5]);
        assert!(same_content(&red.clone(), Some(&red)));
        assert!(!same_content(
            &red,
            Some(&titles::solid_generator(Color::BLACK))
        ));
    }
}
