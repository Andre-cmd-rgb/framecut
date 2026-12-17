//! Media browser: clips grouped by recording day, as a list (Edit page) or a grid of
//! thumbnails (Media page). Folders can be dropped anywhere on the window.

use std::sync::Arc;

use fc_core::MediaId;
use gpui::{
    AnyElement, Context, FontWeight, ImageSource, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, RenderImage, Styled, canvas, div, img, prelude::*, px,
};

use crate::commands;
use crate::media::{Thumbnail, day_label, group_by_day};
use crate::theme::{Theme, mono_font};
use crate::timecode::{out_timecode, short_duration, timecode};
use crate::ui::{action_tooltip, button, header_title, panel_header};
use crate::workspace::Workspace;

/// Converts an RGBA8 thumbnail to the BGRA image GPUI draws.
pub fn render_image(t: &Thumbnail) -> Option<Arc<RenderImage>> {
    let mut bgra = t.rgba.to_vec();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(t.width, t.height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

impl Workspace {
    fn thumbnail(&mut self, id: MediaId, w: f32, h: f32, theme: &Theme) -> AnyElement {
        let item = self.media_item(id);
        let duration = item
            .and_then(|m| m.duration)
            .map(short_duration)
            .unwrap_or_default();
        // Converted once per thumbnail and cached; the catalog sends a new one when it changes.
        let image = match (
            self.thumbnails.get(&id),
            item.and_then(|m| m.thumbnail.as_ref()),
        ) {
            (Some(cached), _) => Some(cached.clone()),
            (None, Some(t)) => render_image(t),
            (None, None) => None,
        };
        if let Some(img) = &image {
            self.thumbnails.entry(id).or_insert_with(|| img.clone());
        }
        let base = div()
            .w(px(w))
            .h(px(h))
            .flex_none()
            .relative()
            .bg(theme.sunken)
            .border_1()
            .border_color(theme.border)
            .overflow_hidden();
        let base = match image {
            Some(i) => base.child(img(ImageSource::Render(i)).size_full()),
            None => {
                // A slot on screen moves its pending thumbnail to the front of the queue
                // (visible thumbnails render in every power profile).
                let queue = self.library.thumbnails().clone();
                base.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme.text_dim)
                        .text_size(px(h * 0.28))
                        .child("▦"),
                )
                .child(
                    canvas(
                        move |b, window, _| {
                            if b.intersects(&window.content_mask().bounds) {
                                queue.on_screen(id);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
            }
        };
        base.when(!duration.is_empty() && w > 90.0, |d| {
            d.child(
                div()
                    .absolute()
                    .right(px(3.))
                    .bottom(px(3.))
                    .px_1()
                    .bg(gpui::black().opacity(0.7))
                    .text_color(gpui::white())
                    .font(mono_font())
                    .text_size(px(10.))
                    .child(duration),
            )
        })
        .into_any_element()
    }

    pub fn render_media_browser(
        &mut self,
        grid: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mac = self.is_mac(cx);
        let groups = group_by_day(&self.media);
        let count = self.media.len();
        let import_keys = commands::command_for::<commands::ImportFolder>()
            .and_then(|c| commands::shortcut(c, mac))
            .unwrap_or_default();

        let header = panel_header(theme)
            .child(header_title("Media"))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.text_dim)
                    .child(format!("{count} clips")),
            )
            .child(div().flex_1())
            .child(
                button("import", "Import…", theme)
                    .tooltip(action_tooltip::<commands::ImportFolder>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.import_folder(w, cx))),
            );

        let mut body = div()
            .id(if grid { "media-grid" } else { "media-list" })
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap_1();

        if self.media.is_empty() {
            body = body.child(
                div()
                    .m_2()
                    .p_4()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_1()
                    .border_1()
                    .border_dashed()
                    .border_color(theme.border)
                    .rounded(px(4.))
                    .text_color(theme.text_muted)
                    .child("Drop a folder of clips here")
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.text_dim)
                            .child(format!("or press {import_keys} to import")),
                    ),
            );
        }

        for (day, indices) in groups {
            body = body.child(
                div()
                    .pt_2()
                    .pb_1()
                    .px_1()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_dim)
                    .child(day_label(&day)),
            );
            let mut group = if grid {
                div().flex().flex_wrap().gap_2()
            } else {
                div().flex().flex_col()
            };
            for i in indices {
                let item = self.media[i].clone();
                let id = item.id;
                let selected = self.selected_media == Some(id);
                let marks = self.marks.get(&id).copied().unwrap_or_default();
                let rate = self.media_frame_rate(id);
                let marked = marks.mark_in.or(marks.mark_out).map(|_| {
                    let a = marks.mark_in.map_or("start".into(), |t| timecode(t, rate));
                    let b = marks
                        .mark_out
                        .map_or("end".into(), |t| out_timecode(t, rate));
                    format!("{a} – {b}")
                });
                let hover = theme.hover;
                let accent = theme.accent;
                let select = cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    this.select_media(id, cx);
                });
                let detail = format!(
                    "{} · {}",
                    item.duration.map_or("--:--".into(), short_duration),
                    item.proxy_status
                );
                let el = if grid {
                    let thumb = self.thumbnail(id, 168.0, 95.0, theme);
                    div()
                        .id(("media", id.0))
                        .w(px(170.))
                        .p(px(1.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .rounded(px(3.))
                        .border_1()
                        .border_color(if selected {
                            accent
                        } else {
                            gpui::transparent_black()
                        })
                        .when(selected, |d| d.bg(theme.accent_soft))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(thumb)
                        .child(
                            div()
                                .px_1()
                                .flex()
                                .justify_between()
                                .text_size(px(12.))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_color(if selected { accent } else { theme.text })
                                        .child(item.name.clone()),
                                )
                                .child(
                                    div()
                                        .text_color(theme.text_dim)
                                        .child(item.proxy_status.clone()),
                                ),
                        )
                        .when_some(marked, |d, m| {
                            d.child(
                                div()
                                    .px_1()
                                    .pb_1()
                                    .font(mono_font())
                                    .text_size(px(10.))
                                    .text_color(theme.accent)
                                    .child(m),
                            )
                        })
                        .on_mouse_down(MouseButton::Left, select)
                        .into_any_element()
                } else {
                    let thumb = self.thumbnail(id, 64.0, 36.0, theme);
                    div()
                        .id(("media", id.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        .p_1()
                        .rounded(px(3.))
                        .border_l_2()
                        .border_color(if selected {
                            accent
                        } else {
                            gpui::transparent_black()
                        })
                        .when(selected, |d| d.bg(theme.accent_soft))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .child(thumb)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(item.name.clone()),
                                )
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_size(px(11.))
                                        .text_color(theme.text_dim)
                                        .child(detail),
                                )
                                .when_some(marked, |d, m| {
                                    d.child(
                                        div()
                                            .font(mono_font())
                                            .text_size(px(10.))
                                            .text_color(theme.accent)
                                            .child(m),
                                    )
                                }),
                        )
                        .on_mouse_down(MouseButton::Left, select)
                        .into_any_element()
                };
                group = group.child(el);
            }
            body = body.child(group);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(theme.panel)
            .child(header)
            .child(body)
    }
}
