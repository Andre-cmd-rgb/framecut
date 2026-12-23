//! Media browser: clips grouped by recording day, as a list (Edit page) or a grid of
//! thumbnails (Media page), and music after them. Files and folders can be dropped anywhere on
//! the window.
//!
//! Only the lines on screen are built, so a project with thousands of clips scrolls like one
//! with ten, and only their posters are asked for ahead of the others.

use std::ops::Range;
use std::rc::Rc;

use fc_core::{MediaId, Time};
use gpui::{
    AnyElement, Context, Div, FontWeight, Hsla, ImageSource, IntoElement, MouseButton,
    MouseDownEvent, ParentElement, Role, SharedString, Stateful, Styled, Window, canvas, div, img,
    prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::icons::Icon;
use crate::media::{
    INCOMPLETE, Marks, MediaItem, SOUND_DAY, SourceState, UNKNOWN_DAY, day_label, group_by_day,
};
use crate::theme::{Theme, mono_font};
use crate::timecode::{picture_out_timecode, picture_timecode, short_duration};
use crate::ui::focus::Control;
use crate::ui::media_keys::ClipLines;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::{
    STATUS_BAR, TEXT, TEXT_SMALL, TEXT_TINY, TEXT_XS, TOP_BAR, accent_text_button, action_tooltip,
    button, fit_name, header_note, header_title, icon, icon_button, labeled_button, panel_header,
    tooltip,
};
use crate::workspace::{Page, Workspace};

/// Grid cells are at least this wide; the grid fills the panel with as many as fit.
const GRID_MIN_CELL: f32 = 156.0;
const GRID_GAP: f32 = 8.0;
const GRID_PAD: f32 = 10.0;
/// The line under a grid thumbnail.
const CAPTION_H: f32 = 20.0;
/// A day's heading and a clip's row in the list.
const DAY_H: f32 = 32.0;
const ROW_H: f32 = 47.0;
/// Lower than this, header included, the browser says what is wrong with a clip in one line.
const LOW_BROWSER: f32 = 280.0;
/// Average glyph width of captions, for choosing a name that fits.
const NAME_CHAR_W: f64 = 6.7;
/// Behind the badge of a clip with a problem, dark enough for white text in both themes.
const PROBLEM_BADGE: u32 = 0x00b3_2d26;
/// Below this width the import buttons are icons only.
const LABELS_FROM: f32 = 330.0;
/// Below this width a list has no room for the number of clips.
const COUNT_FROM: f32 = 240.0;

/// Columns and cell width of the media grid in a panel `width` pixels wide.
pub fn grid_columns(width: f32) -> (usize, f32) {
    let inner = (width - 2.0 * GRID_PAD).max(GRID_MIN_CELL);
    let cols = (((inner + GRID_GAP) / (GRID_MIN_CELL + GRID_GAP)).floor() as usize).max(1);
    let cell = ((inner - GRID_GAP * (cols - 1) as f32) / cols as f32).floor();
    (cols, cell)
}

/// One line of the browser, by the indices of its clips.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Line {
    /// A day's heading and how many clips it has.
    Day(String, usize),
    /// A clip in the list, or a row of the grid.
    Clips(Vec<usize>),
}

/// The browser's lines. The list puts a heading over each day; the grid runs on through the
/// days (each cell names its day), so days with one or two clips leave no gaps.
fn lines(media: &[MediaItem], columns: Option<usize>) -> Vec<Line> {
    let groups = group_by_day(media);
    match columns {
        Some(n) => {
            let order: Vec<usize> = groups.into_iter().flat_map(|(_, i)| i).collect();
            order
                .chunks(n.max(1))
                .map(|c| Line::Clips(c.to_vec()))
                .collect()
        }
        None => groups
            .into_iter()
            .flat_map(|(day, clips)| {
                std::iter::once(Line::Day(day, clips.len()))
                    .chain(clips.into_iter().map(|i| Line::Clips(vec![i])))
            })
            .collect(),
    }
}

/// The browser's lines with their heights, kept from one draw to the next: a scroll reads
/// them, only a change to the media or the columns makes them anew.
#[derive(Debug)]
pub(crate) struct BrowserLines {
    /// The library's revision, how many clips there are, the grid's columns and the height of
    /// a line of clips.
    key: (u64, usize, Option<usize>, u32),
    lines: Rc<Vec<Line>>,
    /// How high each line is, and how many clips it has ([`ClipLines::lines`]).
    sizes: Rc<Vec<(f32, usize)>>,
}

impl BrowserLines {
    fn new(
        rev: u64,
        media: &[MediaItem],
        columns: Option<usize>,
        clips_h: f32,
        last: Option<BrowserLines>,
    ) -> BrowserLines {
        let key = (rev, media.len(), columns, clips_h.to_bits());
        if let Some(last) = last.filter(|l| l.key == key) {
            return last;
        }
        let lines = lines(media, columns);
        let sizes = lines.iter().map(|line| match line {
            Line::Day(..) => (DAY_H, 0),
            Line::Clips(clips) => (clips_h, clips.len()),
        });
        BrowserLines {
            key,
            sizes: Rc::new(sizes.collect()),
            lines: Rc::new(lines),
        }
    }
}

/// The lines on screen, and the room the ones above and below take.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    lines: Range<usize>,
    above: f32,
    below: f32,
}

/// Which of the lines with these heights a list scrolled down by `from` shows in `view` pixels,
/// with a little more on both sides so a wheel step never shows a gap.
fn shown(heights: impl Iterator<Item = f32>, from: f32, view: f32) -> Shown {
    let margin = view / 4.0;
    let (from, to) = (from - margin, from + view + margin);
    let (mut y, mut above, mut below) = (0.0, 0.0, 0.0);
    let (mut first, mut last) = (0, 0);
    for (i, h) in heights.enumerate() {
        if y + h <= from {
            above += h;
            first = i + 1;
            last = first;
        } else if y < to {
            last = i + 1;
        } else {
            below += h;
        }
        y += h;
    }
    Shown {
        lines: first..last,
        above,
        below,
    }
}

/// A thin bar showing the marked part of a clip, or nothing when it has no marks.
fn marks_bar(marks: Marks, duration: Option<Time>, theme: &Theme) -> Option<Div> {
    let duration = duration.filter(|d| *d > Time::ZERO)?;
    if marks.mark_in.is_none() && marks.mark_out.is_none() {
        return None;
    }
    let fraction = |t: Time| (t.seconds() / duration.seconds()).to_f64().clamp(0.0, 1.0) as f32;
    let a = marks.mark_in.map_or(0.0, fraction);
    let b = marks.mark_out.map_or(1.0, fraction).max(a);
    Some(
        div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(3.))
            .bg(gpui::black().opacity(0.55))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(gpui::relative(a))
                    .w(gpui::relative(b - a))
                    .bg(theme.accent),
            ),
    )
}

/// A small label over a thumbnail.
fn badge(text: impl Into<SharedString>) -> Div {
    div()
        .absolute()
        .px(px(4.))
        .rounded(px(2.))
        .bg(gpui::black().opacity(0.66))
        .text_color(gpui::white().opacity(0.92))
        .text_size(px(TEXT_TINY))
        .child(text.into())
}

/// What a grid cell says over its picture: a problem with the file or its colors before how it
/// is previewed. The flag says it is a problem.
fn cell_badge(item: &MediaItem) -> Option<(String, bool)> {
    if let Some(label) = item.state.label() {
        return Some((label.to_string(), item.state.is_offline()));
    }
    if item.incomplete.is_some() {
        return Some((INCOMPLETE.to_string(), true));
    }
    if let Some(c) = &item.color {
        return Some((c.label.to_string(), c.unsupported));
    }
    let status = item.proxy_status.as_str();
    (!matches!(status, "" | "Camera proxy" | "Audio")).then(|| (status.to_string(), false))
}

/// The marked range of a clip as timecode: `00:00:01:00 – end`.
fn marked_text(marks: Marks, rate: fc_core::FrameRate) -> Option<String> {
    marks.mark_in.or(marks.mark_out)?;
    let a = marks
        .mark_in
        .map_or("start".into(), |t| picture_timecode(t, rate));
    let b = marks
        .mark_out
        .map_or("end".into(), |t| picture_out_timecode(t, rate));
    Some(format!("{a} \u{2013} {b}"))
}

/// A clip's tooltip: its path, its day, and what its state, colors and proxy mean.
fn clip_tip(item: &MediaItem, marked: Option<&str>) -> String {
    let mut tip = item.path.display().to_string();
    let mut facts: Vec<String> = Vec::new();
    if !matches!(item.day.as_str(), UNKNOWN_DAY | SOUND_DAY) {
        facts.push(day_label(&item.day));
    }
    if !item.proxy_status.is_empty() {
        facts.push(item.proxy_status.clone());
    }
    if let Some(m) = marked {
        facts.push(format!("marked {m}"));
    }
    if !facts.is_empty() {
        tip.push('\n');
        tip.push_str(&facts.join(" \u{b7} "));
    }
    let more = [
        item.problem(),
        item.color.as_ref().map(|c| c.text.clone()),
        crate::library::proxy_status_help(&item.proxy_status).map(str::to_string),
    ];
    for text in more.into_iter().flatten() {
        tip.push('\n');
        tip.push_str(&text);
    }
    tip
}

impl Workspace {
    /// A clip's picture, `w` by `h`: its poster, a note for music, a warning for a file that
    /// can't be used.
    fn thumbnail(&mut self, item: &MediaItem, w: f32, h: f32, theme: &Theme) -> Div {
        let id = item.id;
        let marks = self.marks.get(&id).copied().unwrap_or_default();
        let base = div()
            .w(px(w))
            .h(px(h))
            .flex_none()
            .relative()
            .bg(theme.sunken)
            .rounded(px(3.))
            .overflow_hidden();
        let glyph = |glyph: Icon, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(icon(glyph, (h * 0.36).clamp(14.0, 30.0), color))
        };
        let base = if item.state.is_offline() {
            base.child(glyph(Icon::Warning, theme.error))
        } else if item.is_audio_only() {
            base.bg(theme.clip_audio)
                .child(glyph(Icon::Music, theme.clip_audio_wave))
        } else if let Some(i) = self.thumbnail_image(id) {
            base.child(img(ImageSource::Render(i)).size_full())
        } else {
            // A slot on screen moves its pending thumbnail to the front of the queue
            // (visible thumbnails render in every power profile).
            let queue = self.library.thumbnails().clone();
            base.child(glyph(Icon::Film, theme.text_dim)).child(
                canvas(
                    move |b, window, _| {
                        if b.intersects(&window.content_mask().bounds) {
                            queue.on_screen(id);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                // Over the glyph: without a place of its own it would lie below it, clipped.
                .inset_0(),
            )
        };
        base.children(marks_bar(marks, item.duration, theme))
    }

    /// Handlers a clip has in the list and in the grid.
    fn clip_handlers(
        &self,
        el: Stateful<Div>,
        item: &MediaItem,
        tip: String,
        selected: bool,
        ring: Hsla,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = item.id;
        let name = item.name.clone();
        let tip = match self.page {
            Page::Edit => {
                let ctrl = if self.is_mac(cx) { "Cmd" } else { "Ctrl" };
                format!("{tip}\nDrag onto the timeline to place it, with {ctrl} to insert it.")
            }
            _ => tip,
        };
        el.cursor_pointer()
            .map(|d| {
                // The clip in the source viewer has the keyboard.
                if self.selected_media == Some(id) {
                    d.control(Role::ListItem, name, ring)
                        .track_focus(&self.bin.focus)
                } else {
                    d.role(Role::ListItem).aria_label(name)
                }
            })
            .aria_selected(selected)
            // Its menu opens beside it, and the tooltip would cover the first rows.
            .when(self.menu.is_none(), |d| d.tooltip(tooltip(tip, None)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.press_media(id, e, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if !selected {
                        this.select_media(id, cx);
                    }
                    let rows = this.media_menu(cx);
                    this.open_menu(rows, e.position, window, cx);
                }),
            )
    }

    /// What a right-click on the selected clips offers.
    fn media_menu(&self, cx: &Context<Self>) -> Vec<MenuRow> {
        let mac = self.is_mac(cx);
        let chosen = self.chosen_media();
        let items: Vec<&MediaItem> = chosen
            .iter()
            .filter_map(|id| self.media_item(*id))
            .collect();
        let offline = items.iter().any(|m| m.state.is_offline());
        let picture = items.iter().any(|m| m.has_video);
        let place = |label: &'static str, command| {
            let item = MenuItem::command(label, command, mac);
            MenuRow::Item(if offline {
                item.disabled("The file can't be used. Relink it first.")
            } else {
                item
            })
        };
        let mut profile = MenuItem::command(
            "Input profile\u{2026}",
            command_for::<commands::ChooseInputProfile>(),
            mac,
        );
        if offline || !picture {
            profile = profile.disabled(if picture {
                "The file can't be used. Relink it first."
            } else {
                "It has no picture"
            });
        }
        let relink = MenuItem {
            run: Some(Workspace::relink_selected),
            ..MenuItem::command(
                if offline {
                    "Relink\u{2026}"
                } else {
                    "Use another file\u{2026}"
                },
                command_for::<commands::RelinkMedia>(),
                mac,
            )
        };
        vec![
            place(
                "Append to timeline",
                command_for::<commands::AppendToTimeline>(),
            ),
            place(
                "Insert at playhead",
                command_for::<commands::InsertAtPlayhead>(),
            ),
            place(
                "Overwrite at playhead",
                command_for::<commands::OverwriteAtPlayhead>(),
            ),
            MenuRow::Separator,
            MenuRow::Item(profile),
            MenuRow::Item(relink),
            MenuRow::Item(MenuItem::command(
                "Show in folder",
                command_for::<commands::ShowMediaInFolder>(),
                mac,
            )),
            MenuRow::Separator,
            MenuRow::Item(MenuItem::command(
                "Remove from project",
                command_for::<commands::RemoveMedia>(),
                mac,
            )),
        ]
    }

    /// Whether `id` is selected, and whether it is the clip in the source viewer.
    fn selection_of(&self, id: MediaId) -> (bool, bool) {
        let first = self.selected_media == Some(id);
        (first || self.bin.is_also_selected(id), first)
    }

    fn grid_cell(
        &mut self,
        item: &MediaItem,
        cell: f32,
        thumb_h: f32,
        ring: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = item.id;
        let (selected, first) = self.selection_of(id);
        let marks = self.marks.get(&id).copied().unwrap_or_default();
        let marked = marked_text(marks, self.media_frame_rate(id));
        let tip = clip_tip(item, marked.as_deref());
        let thumb = self
            .thumbnail(item, cell, thumb_h, theme)
            .when_some(item.duration, |d, t| {
                d.child(
                    badge(short_duration(t))
                        .right(px(4.))
                        .bottom(px(6.))
                        .font(mono_font()),
                )
            })
            .when_some(cell_badge(item), |d, (text, problem)| {
                d.child(
                    badge(text)
                        .left(px(4.))
                        .top(px(4.))
                        .when(problem, |d| d.bg(gpui::rgb(PROBLEM_BADGE))),
                )
            });
        // The grid shows the day without its year.
        let day = match item.day.as_str() {
            SOUND_DAY => "Sound".to_string(),
            UNKNOWN_DAY => String::new(),
            day => day_label(day)
                .split(',')
                .next()
                .unwrap_or_default()
                .to_string(),
        };
        let el = div()
            .id(("media", id.0))
            .relative()
            .group("media-cell")
            .w(px(cell))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .relative()
                    .rounded(px(4.))
                    .child(thumb)
                    // The frame around a thumbnail: accent when selected.
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(px(3.))
                            .border_1()
                            .map(|d| match (selected, first) {
                                (true, true) => d.border_2().border_color(theme.accent),
                                (true, false) => {
                                    d.border_2().border_color(theme.accent.opacity(0.6))
                                }
                                _ => d
                                    .border_color(theme.border_soft)
                                    .group_hover("media-cell", |s| s.border_color(theme.text_dim)),
                            }),
                    ),
            )
            .child(
                div()
                    .h(px(CAPTION_H - 4.0))
                    .px(px(2.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(px(TEXT_SMALL))
                    .whitespace_nowrap()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .map(|d| {
                                if selected {
                                    d.text_color(theme.accent_text)
                                        .font_weight(FontWeight::MEDIUM)
                                } else {
                                    d.text_color(theme.text)
                                }
                            })
                            .children(fit_name(&item.name, f64::from(cell) - 56.0, NAME_CHAR_W)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(TEXT_XS))
                            .text_color(theme.text_dim)
                            .child(day),
                    ),
            )
            .when(first && ring, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(-3.))
                        .left(px(-3.))
                        .right(px(-3.))
                        // Clear of the next line, which is drawn over it.
                        .bottom(px(GRID_GAP - 3.))
                        .rounded(px(5.))
                        .border_2()
                        .border_color(theme.accent_text),
                )
            });
        // Its ring is around it: the picture would cover one inside.
        self.clip_handlers(el, item, tip, selected, gpui::transparent_black(), cx)
            .into_any_element()
    }

    fn list_row(&mut self, item: &MediaItem, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let id = item.id;
        let (selected, first) = self.selection_of(id);
        let marks = self.marks.get(&id).copied().unwrap_or_default();
        let marked = marked_text(marks, self.media_frame_rate(id));
        let tip = clip_tip(item, marked.as_deref());
        let thumb = self.thumbnail(item, 64.0, 36.0, theme);
        let hover = theme.hover;
        let offline = item.state.is_offline();
        let broken = offline || item.incomplete.is_some();
        // Marks take the place of the length and proxy: they are what is appended.
        let detail = match &marked {
            Some(m) if !offline => div()
                .font(mono_font())
                .text_size(px(TEXT_TINY))
                .text_color(theme.accent_text)
                .child(m.clone()),
            _ => div()
                .text_size(px(TEXT_XS))
                .text_color(if broken { theme.error } else { theme.text_dim })
                .child(item.detail()),
        };
        let color = item.color.as_ref().filter(|_| !offline).map(|c| {
            if c.unsupported {
                div()
                    .flex_none()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.error)
                    .child(c.label)
            } else {
                div()
                    .flex_none()
                    .child(icon(Icon::Palette, 12., theme.text_dim))
            }
        });
        let el = div()
            .id(("media", id.0))
            .relative()
            .h(px(ROW_H - 1.0))
            .mb(px(1.))
            .mx_1()
            .px_1p5()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .rounded(px(4.))
            .map(|d| {
                if selected {
                    d.bg(theme.accent_soft)
                } else {
                    d.hover(move |s| s.bg(hover))
                }
            })
            .when(first, |d| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(8.))
                        .bottom(px(8.))
                        .w(px(2.))
                        .rounded(px(1.))
                        .bg(theme.accent),
                )
            })
            .child(thumb)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_size(px(TEXT))
                            .font_weight(FontWeight::MEDIUM)
                            .when(selected, |d| d.text_color(theme.accent_text))
                            .child(item.name.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .whitespace_nowrap()
                            .child(detail.min_w_0().overflow_hidden().text_ellipsis())
                            .children(color),
                    ),
            );
        self.clip_handlers(el, item, tip, selected, theme.accent_text, cx)
            .into_any_element()
    }

    fn day_heading(day: &str, count: usize, theme: &Theme) -> AnyElement {
        div()
            .h(px(DAY_H))
            .flex_none()
            .flex()
            .items_end()
            .justify_between()
            .px(px(10.))
            .pb(px(6.))
            .text_size(px(TEXT_XS))
            .text_color(theme.text_dim)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_muted)
                    .child(day_label(day)),
            )
            .child(count.to_string())
            .into_any_element()
    }

    fn import_buttons(&self, width: f32, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let mac = self.is_mac(cx);
        let make = |id: &'static str, glyph: Icon, label: &'static str| {
            if width < LABELS_FROM {
                icon_button(id, glyph, theme)
            } else {
                labeled_button(id, glyph, label, theme)
            }
        };
        div()
            .flex()
            .flex_none()
            .child(
                make("import-files", Icon::Plus, "Files")
                    .role(Role::Button)
                    .aria_label("Import files")
                    .tooltip(action_tooltip::<commands::ImportFiles>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.import_files(w, cx))),
            )
            .child(
                make("import-folder", Icon::FolderPlus, "Folder")
                    .role(Role::Button)
                    .aria_label("Import a folder")
                    .tooltip(action_tooltip::<commands::ImportFolder>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.import_folder(w, cx))),
            )
    }

    fn empty_browser(theme: &Theme) -> Div {
        div()
            .flex_1()
            .m_3()
            .p_4()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .border_1()
            .border_dashed()
            .border_color(theme.border)
            .rounded(px(6.))
            .child(icon(Icon::FolderPlus, 28., theme.text_dim))
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_muted)
                    .child("No media yet"),
            )
            .child(
                div()
                    .text_size(px(TEXT_SMALL))
                    .text_color(theme.text_dim)
                    .text_center()
                    .child("Drop clips, music or folders here."),
            )
    }

    /// What is wrong with the clip in the source viewer, and the button that solves it. In a
    /// `low` browser one line of it: all of it would take the room of every clip.
    fn media_footer(&self, low: bool, theme: &Theme, cx: &mut Context<Self>) -> Option<Div> {
        let item = self.selected_item()?;
        let (text, problem) = match (item.problem(), &item.color) {
            (Some(text), _) => (text, true),
            (None, Some(c)) => (c.text.clone(), c.unsupported),
            (None, None) => return None,
        };
        let broken = item.state.is_offline() || item.incomplete.is_some();
        let missing = item.state == SourceState::Missing;
        let actions = if broken {
            div()
                .when(missing, |d| {
                    d.child(
                        button("footer-look-again", "Look again", theme)
                            .role(Role::Button)
                            .aria_label("Look for the missing files again")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.look_again_for_media(w, cx)),
                            ),
                    )
                })
                .child(
                    accent_text_button("footer-relink", "Relink\u{2026}", theme)
                        .role(Role::Button)
                        .on_click(cx.listener(|this, _, w, cx| this.relink_selected(w, cx))),
                )
        } else {
            div().child(
                accent_text_button("footer-profile", "Input profile\u{2026}", theme)
                    .role(Role::Button)
                    .on_click(cx.listener(|this, _, w, cx| this.choose_input_profile(w, cx))),
            )
        };
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_1()
                .pl_3()
                .pr_1p5()
                .pt_2()
                .pb_1()
                .bg(theme.bar)
                .border_t_1()
                .border_color(theme.border)
                .text_size(px(TEXT_XS))
                .text_color(theme.text_muted)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap_2()
                        .pr_1p5()
                        .child(
                            icon(
                                if broken { Icon::Warning } else { Icon::Palette },
                                13.,
                                if problem { theme.error } else { theme.text_dim },
                            )
                            .mt(px(1.)),
                        )
                        .child(
                            div()
                                .id("footer-text")
                                .flex_1()
                                .min_w_0()
                                .when(low, |d| {
                                    d.overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .tooltip(tooltip(text.clone(), None))
                                })
                                .child(text),
                        ),
                )
                .child(actions.flex().justify_end().gap_1()),
        )
    }

    /// Whether the list beside the viewer is so low that notes take the room of its clips.
    fn browser_is_low(&self, window_h: f32) -> bool {
        let timeline = self.timeline_shown_height(self.frame_layout.timeline_height);
        window_h - TOP_BAR - STATUS_BAR - self.bars_height() - timeline < LOW_BROWSER
    }

    /// The browser, `width` wide, in a window `window_h` high (it is never taller than that).
    pub fn render_media_browser(
        &mut self,
        grid: bool,
        width: f32,
        window_h: f32,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        if !grid && self.toolbox.open {
            return self.render_toolbox(width, theme, cx);
        }
        let count = self.media.len();
        let title = if grid {
            header_title("Media")
        } else {
            self.browser_switch(width, theme, cx)
        };
        let header = panel_header(theme)
            .child(title)
            .when(count > 0 && (grid || width >= COUNT_FROM), |d| {
                // Beside the import buttons a list has room for the number alone.
                let text = match count {
                    _ if !grid => count.to_string(),
                    1 => "1 clip".to_string(),
                    n => format!("{n} clips"),
                };
                d.child(header_note(text, theme))
            })
            .child(div().flex_1())
            .child(self.import_buttons(width, theme, cx));

        let mut body = div()
            .id(if grid { "media-grid" } else { "media-list" })
            .role(Role::List)
            .aria_label("Media")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.bin.scroll)
            .flex()
            .flex_col();

        if count == 0 {
            body = body.child(Self::empty_browser(theme));
        } else {
            let (cols, cell) = grid_columns(width);
            let thumb_h = (cell * 9.0 / 16.0).round();
            let columns = grid.then_some(cols);
            let clips_h = if grid {
                thumb_h + CAPTION_H + GRID_GAP
            } else {
                ROW_H
            };
            let last = self.bin.lines.take();
            let known = BrowserLines::new(self.library_rev, &self.media, columns, clips_h, last);
            let (lines, sizes) = (Rc::clone(&known.lines), Rc::clone(&known.sizes));
            self.bin.lines = Some(known);
            let from = -f32::from(self.bin.scroll.offset().y);
            let visible = shown(sizes.iter().map(|(h, _)| *h), from, window_h);
            // The room above also holds the grid's own margin.
            let margin = if grid { GRID_PAD } else { 0.0 };
            body = body.child(div().h(px(visible.above + margin)).flex_none());
            let ring = self.bin.focus.is_focused(window) && window.last_input_was_keyboard();
            let current = self.selected_media;
            let drawn = lines[visible.lines.clone()].iter().any(|l| match l {
                Line::Day(..) => false,
                Line::Clips(clips) => clips.iter().any(|&i| Some(self.media[i].id) == current),
            });
            let keyed = ClipLines {
                columns: if grid { cols } else { 1 },
                margin,
                lines: sizes,
            };
            body = self.keyed_clips(body, keyed, drawn, cx);
            for line in &lines[visible.lines.clone()] {
                body = body.child(match line {
                    Line::Day(day, n) => Self::day_heading(day, *n, theme),
                    Line::Clips(indices) if grid => {
                        let mut row = div()
                            .flex_none()
                            .h(px(clips_h))
                            .px(px(GRID_PAD))
                            .flex()
                            .gap(px(GRID_GAP));
                        for &i in indices {
                            let item = self.media[i].clone();
                            row = row.child(self.grid_cell(&item, cell, thumb_h, ring, theme, cx));
                        }
                        row.into_any_element()
                    }
                    Line::Clips(indices) => {
                        // One clip to a line of the list.
                        let mut row = div().flex_none().flex().flex_col();
                        for &i in indices {
                            let item = self.media[i].clone();
                            row = row.child(self.list_row(&item, theme, cx));
                        }
                        row.into_any_element()
                    }
                });
            }
            body = body.child(div().h(px(visible.below + 12.0)).flex_none());
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(body)
            .children(self.media_footer(!grid && self.browser_is_low(window_h), theme, cx))
            .children(self.render_import_strip(theme, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::ColorNote;

    #[test]
    fn the_grid_fills_its_panel() {
        let (cols, cell) = grid_columns(760.0);
        assert_eq!(cols, 4);
        assert!(cell >= 156.0 && cell * 4.0 + 8.0 * 3.0 + 20.0 <= 760.0);
        assert_eq!(grid_columns(100.0).0, 1);
        assert_eq!(grid_columns(1600.0).0, 9);
    }

    fn item(id: u64, day: &str) -> MediaItem {
        MediaItem {
            day: day.into(),
            ..MediaItem::new(MediaId(id), format!("{id}.mov"))
        }
    }

    #[test]
    fn lines_follow_the_days() {
        let media = [
            item(1, "2026-08-05"),
            item(2, "2026-08-05"),
            item(3, "2026-08-06"),
        ];
        let clip = |i| Line::Clips(vec![i]);
        assert_eq!(
            lines(&media, None),
            [
                Line::Day("2026-08-05".into(), 2),
                clip(0),
                clip(1),
                Line::Day("2026-08-06".into(), 1),
                clip(2)
            ]
        );
        assert_eq!(
            lines(&media, Some(2)),
            [Line::Clips(vec![0, 1]), Line::Clips(vec![2])]
        );
    }

    /// Scrolling and pictures arriving read the lines there are.
    #[test]
    fn lines_are_made_once_for_the_same_media() {
        let media = [item(1, "2026-08-05"), item(2, "2026-08-06")];
        let first = BrowserLines::new(1, &media, None, ROW_H, None);
        let lines = Rc::clone(&first.lines);
        assert_eq!(lines.len(), 4);
        assert_eq!(first.sizes[..2], [(DAY_H, 0), (ROW_H, 1)]);
        let again = BrowserLines::new(1, &media, None, ROW_H, Some(first));
        assert!(Rc::ptr_eq(&again.lines, &lines));
        for (rev, count, columns, h) in [
            (2, 2, None, ROW_H),
            (1, 1, None, ROW_H),
            (1, 2, Some(3), ROW_H),
            (1, 2, None, 100.0),
        ] {
            let last = BrowserLines::new(1, &media, None, ROW_H, None);
            let old = Rc::clone(&last.lines);
            let new = BrowserLines::new(rev, &media[..count], columns, h, Some(last));
            assert!(!Rc::ptr_eq(&new.lines, &old));
        }
    }

    /// However long the list, only what fits is built, and the whole keeps its height.
    #[test]
    fn only_the_lines_on_screen_are_built() {
        let heights = vec![50.0; 5000];
        let total: f32 = heights.iter().sum();
        for from in [0.0, 1234.0, 120_000.0, total - 600.0] {
            let s = shown(heights.iter().copied(), from, 600.0);
            assert!(s.lines.len() <= 20, "{s:?}");
            let built = s.lines.len() as f32 * 50.0;
            assert_eq!(s.above + built + s.below, total);
            // What is on screen is among them.
            assert!(s.above <= from.max(0.0));
            assert!(s.above + built >= (from + 600.0).min(total));
        }
        // A list that got shorter while scrolled down.
        let past = shown(heights[..3].iter().copied(), 9_000.0, 600.0);
        assert_eq!((past.lines, past.above, past.below), (3..3, 150.0, 0.0));
        assert_eq!(shown([].into_iter(), 0.0, 600.0).lines, 0..0);
    }

    #[test]
    fn a_problem_shows_before_the_proxy_state() {
        let mut m = item(1, "2026-08-05");
        m.proxy_status = "Camera proxy".into();
        assert_eq!(cell_badge(&m), None);
        m.proxy_status = "No proxy".into();
        assert_eq!(cell_badge(&m), Some(("No proxy".into(), false)));
        m.color = Some(ColorNote {
            unsupported: true,
            label: "HDR",
            text: "It is HDR.".into(),
        });
        assert_eq!(cell_badge(&m), Some(("HDR".into(), true)));
        assert!(clip_tip(&m, None).contains("It is HDR."));
        m.state = SourceState::Missing;
        assert_eq!(cell_badge(&m), Some(("Missing".into(), true)));
        assert!(clip_tip(&m, None).contains("not where it was"));
    }
}
