//! The Color page's shot strip: every video clip in timeline order, as the frame at its in
//! point with its number and name. The shot being graded is framed in the accent and kept in
//! view, graded shots carry a dot, and a click moves to a shot (as do Up and Down, the previous
//! and next edit). The strip is one stop for Tab, on that shot; Left and Right move on.

use fc_core::{ClipId, MediaId, Time};
use fc_timeline::TrackKind;
use gpui::{
    Context, FontWeight, ImageSource, IntoElement, ParentElement, Role, Styled, div, img,
    prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::grade::is_graded;
use crate::icons::Icon;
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
/// The strip's height: its header and one row of shots.
pub const SHOTS_H: f32 = HEADER + THUMB_H + 22.0;

/// What a card shows, read before the pictures (which need `&mut Workspace`).
struct Shot {
    id: ClipId,
    media: MediaId,
    source_in: Time,
    name: String,
    graded: bool,
}

/// Video clips in timeline order, top track first where two start together.
fn timeline_order(clips: &mut [(Time, usize, ClipId)]) {
    clips.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
}

impl Workspace {
    fn shots(&self) -> Vec<Shot> {
        let seq = self.sequence();
        let mut order: Vec<(Time, usize, ClipId)> = seq
            .tracks_of(TrackKind::Video)
            .enumerate()
            .flat_map(|(level, t)| {
                t.clips()
                    .iter()
                    // Titles and colors are drawn over the graded picture, never graded.
                    .filter(|c| !c.is_generator())
                    .map(move |c| (c.timeline_start, level, c.id))
            })
            .collect();
        timeline_order(&mut order);
        order
            .into_iter()
            .filter_map(|(_, _, id)| {
                let c = seq.clip(id)?;
                Some(Shot {
                    id,
                    media: c.media,
                    source_in: c.source_in,
                    name: self.clip_name(c),
                    graded: is_graded(c),
                })
            })
            .collect()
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

    pub fn render_shots(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let shots = self.shots();
        let current = self.grade_target();
        let position = current.and_then(|c| shots.iter().position(|s| s.id == c));
        // Keep the shot being graded in view when it changes (Up and Down, playback), but
        // leave the strip where the user scrolled it otherwise.
        if current != self.shots_shown {
            self.shots_shown = current;
            if let Some(p) = position {
                self.shots_scroll.scroll_to_item(p);
            }
        }
        let graded = shots.iter().filter(|s| s.graded).count();
        let keys = |c: Option<&'static commands::Command>| {
            c.and_then(|c| commands::shortcut(c, mac))
                .unwrap_or_default()
        };

        let mut cards = Vec::with_capacity(shots.len());
        for (n, shot) in shots.iter().enumerate() {
            let id = shot.id;
            let active = Some(id) == current;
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
                    .map(|d| {
                        if n == position.unwrap_or(0) {
                            d.control(Role::ListBoxOption, name.clone(), theme.accent_text)
                                .key_context(format!("{} {ROW}", focus::CONTEXT).as_str())
                                .track_focus(&self.shots_focus)
                        } else {
                            d.role(Role::ListBoxOption).aria_label(name.clone())
                        }
                    })
                    .aria_selected(active)
                    .aria_position_in_set(n + 1)
                    .aria_size_of_set(shots.len())
                    .group("shot")
                    .flex_none()
                    .p(px(RIM))
                    .rounded(px(4. + RIM))
                    .cursor_pointer()
                    .child(card)
                    .tooltip(crate::ui::tooltip(name, None))
                    .on_click(cx.listener(move |this, _, _, cx| this.go_to_shot(id, cx)))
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
                    .gap(px(8. - 2. * RIM))
                    .px(px(12. - RIM))
                    .children(cards)
                    .when(shots.is_empty(), |d| {
                        d.text_color(theme.text_dim)
                            .child("No video on the timeline yet.")
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shots_run_in_timeline_order_top_track_first() {
        let t = Time::from_secs_int;
        let mut clips = vec![
            (t(4), 0, ClipId(1)),
            (t(0), 0, ClipId(2)),
            (t(4), 1, ClipId(3)), // V2 over V1 at the same start
            (t(2), 1, ClipId(4)),
        ];
        timeline_order(&mut clips);
        let ids: Vec<u64> = clips.iter().map(|c| c.2.0).collect();
        assert_eq!(ids, [2, 4, 3, 1]);
    }
}
