//! The Color page's shot strip: every video clip in timeline order, as the frame at its in
//! point with its number and name. The shot being graded is framed in the accent and kept in
//! view, graded shots carry a dot, and a click moves to a shot (as do Up and Down, the previous
//! and next edit). Ctrl- and Shift-clicks select several, to paste one grade onto all of them.
//! The strip is one stop for Tab, on that shot; Left and Right move on.
//!
//! A film has thousands of shots and the strip shows a dozen: only cards in view are made, and
//! the list they come from only when the timeline changed.

use std::collections::HashSet;
use std::ops::Range;
use std::rc::Rc;

use fc_core::{ClipId, MediaId, Time};
use fc_timeline::{Clip, Project, Sequence, TrackKind};
use gpui::{
    ClickEvent, Context, FontWeight, ImageSource, IntoElement, Modifiers, MouseButton,
    MouseDownEvent, ParentElement, Pixels, Point, Role, Styled, Window, div, img, point,
    prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::grade::is_graded;
use crate::icons::Icon;
use crate::media::MediaItem;
use crate::media_bin::click;
use crate::names;
use crate::selection::{TimelineSelection, with_partners};
use crate::theme::Theme;
use crate::ui::focus::{
    self, Control, FirstInRow, LastInRow, NextInRow, PreviousInRow, ROW, Scrolls,
};
use crate::ui::timeline::Head;
use crate::ui::{
    HEADER, TEXT_TINY, TEXT_XS, fit_name, header_note, header_title, icon, keycap, panel_header,
};
use crate::workspace::Workspace;

const THUMB_H: f32 = 68.0;
const THUMB_W: f32 = 121.0;
/// Around a card, for the focus ring: inside, the picture would cover it.
const RIM: f32 = 2.0;
const CARD_W: f32 = THUMB_W + 2.0 * RIM;
const CARD_H: f32 = THUMB_H + 2.0 * RIM;
/// Between two cards, and before the first and after the last.
const GAP: f32 = 8.0 - 2.0 * RIM;
const EDGE: f32 = 12.0 - RIM;
/// The strip's height: its header and one row of shots.
pub const SHOTS_H: f32 = HEADER + THUMB_H + 22.0;

/// What a card shows.
#[derive(Debug)]
struct Shot {
    id: ClipId,
    media: MediaId,
    source_in: Time,
    name: String,
    graded: bool,
}

/// The strip's shots, kept from one draw to the next.
#[derive(Debug, Default)]
pub struct ShotList {
    /// The project's file and generation, the sequence and the library's revision.
    key: Option<(u64, u64, usize, u64)>,
    shots: Rc<Vec<Shot>>,
}

/// Video clips in timeline order, top track first where two start together.
fn in_timeline_order(seq: &Sequence) -> Vec<&Clip> {
    let mut clips: Vec<(usize, &Clip)> = seq
        .tracks_of(TrackKind::Video)
        .enumerate()
        .flat_map(|(level, t)| t.clips().iter().map(move |c| (level, c)))
        // Titles and colors are drawn over the graded picture, never graded.
        .filter(|(_, c)| !c.is_generator())
        .collect();
    clips.sort_by(|(a, x), (b, y)| x.timeline_start.cmp(&y.timeline_start).then(b.cmp(a)));
    clips.into_iter().map(|(_, c)| c).collect()
}

fn shots_of(seq: &Sequence, media: &[MediaItem], project: &Project) -> Vec<Shot> {
    let names = names::media_names(media, project);
    let shot = |c: &Clip| Shot {
        id: c.id,
        media: c.media,
        source_in: c.source_in,
        name: (names.get(&c.media).cloned()).unwrap_or_else(|| c.media.to_string()),
        graded: is_graded(c),
    };
    in_timeline_order(seq).into_iter().map(shot).collect()
}

/// Where card `n` starts on the strip.
fn card_x(n: usize) -> f32 {
    EDGE + n as f32 * (CARD_W + GAP)
}

/// How long the strip is.
fn strip_len(count: usize) -> f32 {
    card_x(count) - GAP + EDGE
}

/// The strip's offset once card `n` of `count` is in view, `view` wide, from the offset it has.
fn offset_showing(n: usize, count: usize, offset: f32, view: f32) -> f32 {
    let most = (strip_len(count) - view).max(0.0);
    focus::scrolled((0.0, view), (offset + card_x(n), CARD_W), offset, most).0
}

/// The cards in view, and perhaps one more on either side.
fn cards_in_view(count: usize, offset: f32, view: f32) -> Range<usize> {
    let from = (-offset).min(strip_len(count) - view).max(0.0);
    let card = |x: f32| ((x - EDGE).max(0.0) / (CARD_W + GAP)) as usize;
    let end = (card(from + view) + 1).min(count);
    card(from).min(end)..end
}

impl Workspace {
    fn shots(&mut self) -> Rc<Vec<Shot>> {
        let (file, rev) = (&self.file, self.library_rev);
        let key = Some((file.id(), file.generation(), self.seq, rev));
        if self.shots.key != key {
            let shots = shots_of(self.sequence(), &self.media, &self.project);
            self.shots = ShotList {
                key,
                shots: Rc::new(shots),
            };
        }
        Rc::clone(&self.shots.shots)
    }

    fn go_to_shot(&mut self, clip: ClipId, cx: &mut Context<Self>) {
        let Some(start) = self.sequence().clip(clip).map(|c| c.timeline_start) else {
            return;
        };
        // The grade follows the selection, else the shot under the playhead. Moving the
        // playhead is enough unless another layer covers the shot there; a selection would
        // pin the grade to this shot when Up and Down move on.
        self.selection.clear();
        self.seek_timeline(start, cx);
        if self.sequence().at(start).video.first().map(|l| l.clip) != Some(clip) {
            self.select_clip(clip, false, cx);
        }
        let width = f64::from(f32::from(self.tl.lanes.get().size.width));
        if width > 0.0 {
            self.tl.scale.reveal(start, width);
        }
        cx.notify();
    }

    /// A click on a shot. With Shift every shot up to it is selected, with Ctrl (Cmd on
    /// macOS) it is added or removed, as in the media browser; a grade is pasted onto all of
    /// them. The one being graded stays the first, so the viewer stays on it.
    fn click_shot(&mut self, clip: ClipId, modifiers: Modifiers, cx: &mut Context<Self>) {
        if !modifiers.shift && !modifiers.secondary(cx) {
            self.go_to_shot(clip, cx);
            return;
        }
        let order: Vec<ClipId> = self.shots().iter().map(|s| s.id).collect();
        let current = self.grade_target();
        let selected: HashSet<ClipId> = self.selection.clips().iter().copied().collect();
        let also: Vec<ClipId> = (order.iter().copied())
            .filter(|id| Some(*id) != current && selected.contains(id))
            .collect();
        let (first, others) = click(&order, current, &also, clip, modifiers.shift);
        // Alone, the shot under the playhead needs no selection (see `go_to_shot`).
        self.selection.clear();
        if !others.is_empty() || self.grade_target() != first {
            let clips: Vec<ClipId> = first.into_iter().chain(others).collect();
            let clips = with_partners(self.sequence(), self.tl.linked, &clips);
            self.selection = TimelineSelection::clips_from(clips);
        }
        self.show_grade_target(cx);
        cx.notify();
    }

    /// Right-click on a shot: goes to it, unless it is one of several selected, and offers
    /// what can be done to its grade.
    fn shot_menu(
        &mut self,
        clip: ClipId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selection.contains_clip(clip) && self.grade_target() != Some(clip) {
            self.go_to_shot(clip, cx);
        }
        let rows = self.grade_menu_rows(self.is_mac(cx));
        self.open_menu(rows, at, window, cx);
    }

    /// The shot the keyboard goes to on the strip, from the one it is on.
    fn move_on_shots(
        &mut self,
        to: impl FnOnce(Option<usize>, usize) -> usize,
        cx: &mut Context<Self>,
    ) {
        let shots = self.shots();
        let current = self.grade_target();
        let at = current.and_then(|c| shots.iter().position(|s| s.id == c));
        let last = shots.len().saturating_sub(1);
        if let Some(shot) = shots.get(to(at, last).min(last))
            && Some(shot.id) != current
        {
            self.go_to_shot(shot.id, cx);
        }
    }

    /// The strip, as wide as the window: `width`.
    pub fn render_shots(
        &mut self,
        width: Pixels,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let shots = self.shots();
        let current = self.grade_target();
        let position = current.and_then(|c| shots.iter().position(|s| s.id == c));
        // Keep the shot being graded in view when it changes (Up and Down, playback), but
        // leave the strip where the user scrolled it otherwise.
        let scroll = self.shots_scroll.offset();
        let mut offset = f32::from(scroll.x);
        if current != self.shots_shown {
            self.shots_shown = current;
            if let Some(p) = position {
                offset = offset_showing(p, shots.len(), offset, f32::from(width));
                self.shots_scroll.set_offset(point(px(offset), scroll.y));
            }
        }
        let graded = shots.iter().filter(|s| s.graded).count();
        let selected: HashSet<ClipId> = self.selection.clips().iter().copied().collect();
        let chosen = shots.iter().filter(|s| selected.contains(&s.id)).count();
        let keys = |c: Option<&'static commands::Command>| {
            c.and_then(|c| commands::shortcut(c, mac))
                .unwrap_or_default()
        };

        // The keyboard's stop is there also when it is scrolled out of view.
        let stop = position.unwrap_or(0);
        let view = cards_in_view(shots.len(), offset, f32::from(width));
        let before = (stop < view.start).then_some(stop);
        let after = (view.end..shots.len()).contains(&stop).then_some(stop);
        let mut cards = Vec::with_capacity(view.len() + 1);
        for n in before.into_iter().chain(view).chain(after) {
            let shot = &shots[n];
            let id = shot.id;
            let active = Some(id) == current;
            let selected = selected.contains(&id);
            let head = self.head(shot.media, shot.source_in);
            let label = fit_name(&shot.name, f64::from(THUMB_W) - 34.0, 6.0).unwrap_or_default();
            let name = format!(
                "Shot {}: {}{}",
                n + 1,
                shot.name,
                if shot.graded { " (graded)" } else { "" }
            );
            let picture = match &head {
                Head::Image(image) => img(ImageSource::Render(image.clone()))
                    .size_full()
                    .into_any_element(),
                pending => div()
                    .size_full()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(Icon::Film, 18., theme.text_dim))
                    .children(
                        pending
                            .promoter(&self.library)
                            .map(|p| p.absolute().size_full()),
                    )
                    .into_any_element(),
            };
            let card = div()
                .relative()
                .w(px(THUMB_W))
                .h(px(THUMB_H))
                .rounded(px(4.))
                .overflow_hidden()
                .bg(theme.sunken)
                .child(picture)
                // Number and name over the picture.
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .h(px(18.))
                        .px_1p5()
                        .flex()
                        .items_center()
                        .gap_1()
                        .bg(gpui::black().opacity(0.6))
                        .text_size(px(TEXT_TINY))
                        .text_color(gpui::white().opacity(0.92))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(format!("{:02}", n + 1)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(label),
                        ),
                )
                .when(shot.graded, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top(px(5.))
                            .right(px(5.))
                            .size(px(7.))
                            .rounded_full()
                            .border_1()
                            .border_color(gpui::black().opacity(0.5))
                            .bg(theme.accent),
                    )
                })
                .child(div().absolute().inset_0().rounded(px(4.)).map(|d| {
                    if active {
                        d.border_2().border_color(theme.accent)
                    } else if selected {
                        d.border_2().border_color(theme.accent.opacity(0.55))
                    } else {
                        let hover = theme.text_dim;
                        d.border_1()
                            .border_color(theme.border_soft)
                            .group_hover("shot", move |s| s.border_color(hover))
                    }
                }));
            cards.push(
                div()
                    .id(("shot", id.0))
                    .absolute()
                    .top_0()
                    .left(px(card_x(n)))
                    .map(|d| {
                        if n == stop {
                            d.control(Role::ListBoxOption, name.clone(), theme.accent_text)
                                .key_context(format!("{} {ROW}", focus::CONTEXT).as_str())
                                .track_focus(&self.shots_focus)
                        } else {
                            d.role(Role::ListBoxOption).aria_label(name.clone())
                        }
                    })
                    .aria_selected(active || selected)
                    .aria_position_in_set(n + 1)
                    .aria_size_of_set(shots.len())
                    .group("shot")
                    .p(px(RIM))
                    .rounded(px(4. + RIM))
                    .cursor_pointer()
                    .child(card)
                    // Not over the menu a right-click opens.
                    .when(self.menu.is_none(), |d| {
                        d.tooltip(crate::ui::tooltip(name, None))
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.shot_menu(id, e.position, window, cx)
                        }),
                    )
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        this.click_shot(id, e.modifiers(), cx)
                    }))
                    .into_any_element(),
            );
        }

        let header = panel_header(theme)
            .child(header_title("Shots"))
            .child(header_note(
                match position {
                    Some(p) => format!("{} of {}", p + 1, shots.len()),
                    None => format!("{}", shots.len()),
                },
                theme,
            ))
            .when(graded > 0, |d| {
                d.child(header_note(format!("\u{00b7} {graded} graded"), theme))
            })
            .when(chosen > 1, |d| {
                d.child(header_note(format!("\u{00b7} {chosen} selected"), theme))
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .pr_1p5()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
                    .whitespace_nowrap()
                    .child(keycap(keys(command_for::<commands::PreviousEdit>()), theme))
                    .child(keycap(keys(command_for::<commands::NextEdit>()), theme))
                    .child("previous, next shot"),
            );

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(
                div()
                    .id("shots")
                    .role(Role::ListBox)
                    .aria_label("Shots")
                    .on_action(cx.listener(|this, _: &PreviousInRow, _, cx| {
                        this.move_on_shots(|at, _| at.unwrap_or(0).saturating_sub(1), cx)
                    }))
                    .on_action(cx.listener(|this, _: &NextInRow, _, cx| {
                        this.move_on_shots(|at, _| at.map_or(0, |n| n + 1), cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &FirstInRow, _, cx| this.move_on_shots(|_, _| 0, cx)),
                    )
                    .on_action(cx.listener(|this, _: &LastInRow, _, cx| {
                        this.move_on_shots(|_, last| last, cx)
                    }))
                    .flex_1()
                    .min_h_0()
                    .overflow_x_scroll()
                    .scrolls_to_controls(&self.shots_scroll)
                    .flex()
                    .items_center()
                    .map(|d| {
                        if shots.is_empty() {
                            return d
                                .px(px(EDGE))
                                .text_color(theme.text_dim)
                                .child("No video on the timeline yet.");
                        }
                        d.child(
                            div()
                                .relative()
                                .flex_none()
                                .w(px(strip_len(shots.len())))
                                .h(px(CARD_H))
                                .children(cards),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use fc_core::FrameRate;
    use fc_timeline::{Edit, Generator, NewClip, Placement};

    use super::*;

    #[test]
    fn shots_run_in_timeline_order_top_track_first() {
        let t = Time::from_secs_int;
        let mut p = Project::new();
        p.add_sequence("S", FrameRate::FPS_24);
        let [a, b] = ["a.mov", "b.mov"].map(|name| p.add_media(name));
        let [v1, v2] = [0, 1].map(|_| {
            let kind = TrackKind::Video;
            let made = p.apply(0, Edit::AddTrack { kind, index: None });
            made.unwrap().track.unwrap()
        });
        let mut place = |track, at, media| {
            let edit = Edit::Overwrite {
                tracks: vec![track],
                at: t(at),
                clip: NewClip::new(media, t(at), t(2)),
            };
            p.apply(0, edit).unwrap();
        };
        place(v1, 4, a);
        place(v1, 0, a);
        place(v2, 4, b); // over V1, at the same start
        place(v2, 2, b);
        let title = Edit::PlaceGenerator {
            tracks: vec![v2],
            placement: Placement::Overwrite(t(8)),
            generator: Generator::solid_color([0.0; 3]),
            duration: t(1),
        };
        p.apply(0, title).unwrap();
        let shots = shots_of(p.sequence(0).unwrap(), &[], &p);
        let shots: Vec<_> = shots.iter().map(|s| (s.source_in, &*s.name)).collect();
        assert_eq!(shots, [(t(0), "a"), (t(2), "b"), (t(4), "b"), (t(4), "a")]);
    }

    #[test]
    fn only_cards_in_view_are_made() {
        let view = 1440.0;
        for count in [0, 1, 11, 12, 5000] {
            let most = (strip_len(count) - view).max(0.0);
            for offset in [0.0, 100.0, 129.0, 4000.5, most, most + 500.0] {
                // GPUI draws within the limits, whatever it was told.
                let from = offset.min(most);
                let cards = cards_in_view(count, -offset, view);
                assert!(cards.len() <= 13, "{cards:?}");
                for n in 0..count {
                    let (start, end) = (card_x(n), card_x(n) + CARD_W);
                    if end > from && start < from + view {
                        assert!(cards.contains(&n), "{n} of {count} at {offset}: {cards:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_shot_graded_is_brought_into_view() {
        let view = 1000.0;
        let seen = |n, offset: f32| {
            let start = card_x(n) + offset;
            start >= 0.0 && start + CARD_W <= view
        };
        // Where it is seen already, nothing moves.
        assert_eq!(offset_showing(3, 200, -10.0, view), -10.0);
        for n in [0, 50, 199] {
            for from in [0.0, -3000.0, -20_000.0] {
                let to = offset_showing(n, 200, from, view);
                assert!(seen(n, to), "{n} from {from}: {to}");
                assert!(cards_in_view(200, to, view).contains(&n));
            }
        }
        // All of a short strip is in view.
        assert_eq!(offset_showing(2, 3, 0.0, view), 0.0);
    }
}
