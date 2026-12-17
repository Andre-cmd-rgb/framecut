//! The Color page's shot strip: every video clip in timeline order, as a poster frame with
//! its number and name. The shot being graded is framed in the accent, graded shots carry a
//! dot, and a click moves to a shot (as do Up and Down, the previous and next edit).

use fc_core::ClipId;
use fc_timeline::TrackKind;
use gpui::{
    Context, FontWeight, ImageSource, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    Styled, div, img, prelude::*, px,
};

use crate::commands::{self, command_for};
use crate::grade::clip_grade;
use crate::icons::Icon;
use crate::theme::Theme;
use crate::ui::{HEADER, TEXT_XS, fit_name, header_note, header_title, icon, keycap, panel_header};
use crate::workspace::Workspace;

const THUMB_H: f32 = 68.0;
const THUMB_W: f32 = 121.0;
/// The strip's height: its header and one row of shots.
pub const SHOTS_H: f32 = HEADER + THUMB_H + 22.0;

impl Workspace {
    /// Video clips in timeline order (then top track first where two start together).
    fn shots(&self) -> Vec<ClipId> {
        let seq = self.sequence();
        let video: Vec<_> = seq.tracks_of(TrackKind::Video).collect();
        let mut shots: Vec<_> = video
            .iter()
            .enumerate()
            .flat_map(|(level, t)| {
                t.clips()
                    .iter()
                    .map(move |c| (c.timeline_start, level, c.id))
            })
            .collect();
        shots.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        shots.into_iter().map(|(_, _, id)| id).collect()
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

    pub fn render_shots(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let shots = self.shots();
        let current = self.grade_target();
        let position = current.and_then(|c| shots.iter().position(|s| *s == c));
        let graded = shots
            .iter()
            .filter(|id| {
                self.sequence()
                    .clip(**id)
                    .is_some_and(|c| clip_grade(c) != Default::default())
            })
            .count();
        let keys = |c: Option<&'static commands::Command>| {
            c.and_then(|c| commands::shortcut(c, mac))
                .unwrap_or_default()
        };

        let mut cards = Vec::new();
        for (n, &id) in shots.iter().enumerate() {
            let Some(clip) = self.sequence().clip(id).cloned() else {
                continue;
            };
            let name = self.clip_name(&clip);
            let is_graded = clip_grade(&clip) != Default::default();
            let active = Some(id) == current;
            let thumb = self.thumbnail_image(clip.media);
            let label = fit_name(&name, f64::from(THUMB_W) - 34.0, 6.0).unwrap_or_default();
            cards.push(
                div()
                    .id(("shot", id.0))
                    .group("shot")
                    .flex_none()
                    .relative()
                    .w(px(THUMB_W))
                    .h(px(THUMB_H))
                    .rounded(px(4.))
                    .overflow_hidden()
                    .bg(theme.sunken)
                    .cursor_pointer()
                    .map(|d| match thumb {
                        Some(image) => d.child(img(ImageSource::Render(image)).size_full()),
                        None => d.child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(Icon::Film, 18., theme.text_dim)),
                        ),
                    })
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
                            .text_size(px(10.))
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
                    .when(is_graded, |d| {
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
                    }))
                    .tooltip(crate::ui::tooltip(format!("Shot {}: {name}", n + 1), None))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                            this.go_to_shot(id, cx);
                            cx.stop_propagation();
                        }),
                    )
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
                    .items_center()
                    .gap_1()
                    .pr_1p5()
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text_dim)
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
                    .flex_1()
                    .min_h_0()
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .children(cards)
                    .when(shots.is_empty(), |d| {
                        d.text_color(theme.text_dim)
                            .child("No video on the timeline yet.")
                    }),
            )
    }
}
