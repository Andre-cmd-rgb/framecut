//! Media browser: clips grouped by recording day, as a list (Edit page) or a grid of
//! thumbnails (Media page). Folders can be dropped anywhere on the window.

use std::sync::Arc;

use fc_core::{MediaId, Time};
use gpui::{
    Context, Div, FontWeight, ImageSource, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    RenderImage, Styled, canvas, div, img, prelude::*, px,
};

use crate::commands;
use crate::icons::Icon;
use crate::media::{Marks, Thumbnail, day_label, group_by_day};
use crate::theme::{Theme, mono_font};
use crate::timecode::{picture_out_timecode, picture_timecode, short_duration};
use crate::ui::{
    TEXT, TEXT_SMALL, TEXT_TINY, TEXT_XS, action_tooltip, fit_name, header_note, header_title,
    icon, keycap, labeled_button, panel_header, tooltip,
};
use crate::workspace::Workspace;

/// Grid cells are at least this wide; the grid fills the panel with as many as fit.
const GRID_MIN_CELL: f32 = 156.0;
const GRID_GAP: f32 = 8.0;
const GRID_PAD: f32 = 10.0;
/// Average glyph width of captions, for choosing a name that fits.
const NAME_CHAR_W: f64 = 6.7;

/// Converts an RGBA8 thumbnail to the BGRA image GPUI draws.
pub fn render_image(t: &Thumbnail) -> Option<Arc<RenderImage>> {
    let mut bgra = t.rgba.to_vec();
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let buffer = image::RgbaImage::from_raw(t.width, t.height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// Columns and cell width of the media grid in a panel `width` pixels wide.
pub fn grid_columns(width: f32) -> (usize, f32) {
    let inner = (width - 2.0 * GRID_PAD).max(GRID_MIN_CELL);
    let cols = (((inner + GRID_GAP) / (GRID_MIN_CELL + GRID_GAP)).floor() as usize).max(1);
    let cell = ((inner - GRID_GAP * (cols - 1) as f32) / cols as f32).floor();
    (cols, cell)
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
fn badge(text: impl Into<gpui::SharedString>) -> Div {
    div()
        .absolute()
        .px(px(4.))
        .rounded(px(2.))
        .bg(gpui::black().opacity(0.66))
        .text_color(gpui::white().opacity(0.92))
        .text_size(px(TEXT_TINY))
        .child(text.into())
}

impl Workspace {
    /// The media's poster frame as a GPUI image: converted once and cached; the catalog sends
    /// a new thumbnail when it changes.
    pub fn thumbnail_image(&mut self, id: MediaId) -> Option<Arc<RenderImage>> {
        if let Some(cached) = self.thumbnails.get(&id) {
            return Some(cached.clone());
        }
        let image = self
            .media_item(id)
            .and_then(|m| m.thumbnail.as_ref())
            .and_then(render_image)?;
        self.thumbnails.insert(id, image.clone());
        Some(image)
    }

    fn thumbnail(&mut self, id: MediaId, w: f32, h: f32, theme: &Theme) -> Div {
        let item = self.media_item(id);
        let duration = item.and_then(|m| m.duration);
        let marks = self.marks.get(&id).copied().unwrap_or_default();
        let status = item
            .map(|m| m.proxy_status.clone())
            .filter(|s| s != "Camera proxy" && s != "Audio");
        let base = div()
            .w(px(w))
            .h(px(h))
            .flex_none()
            .relative()
            .bg(theme.sunken)
            .rounded(px(3.))
            .overflow_hidden();
        let base = match self.thumbnail_image(id) {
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
                        .child(icon(
                            Icon::Film,
                            (h * 0.32).clamp(12.0, 28.0),
                            theme.text_dim,
                        )),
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
        let large = w > 90.0;
        base.when(large, |d| {
            d.when_some(duration, |d, t| {
                d.child(
                    badge(short_duration(t))
                        .right(px(4.))
                        .bottom(px(6.))
                        .font(mono_font()),
                )
            })
            .when_some(status, |d, s| d.child(badge(s).left(px(4.)).top(px(4.))))
        })
        .children(marks_bar(marks, duration, theme))
    }

    pub fn render_media_browser(
        &mut self,
        grid: bool,
        width: f32,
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
            .when(count > 0, |d| {
                d.child(header_note(
                    format!("{count} {}", if count == 1 { "clip" } else { "clips" }),
                    theme,
                ))
            })
            .child(div().flex_1())
            .child(
                labeled_button("import", Icon::FolderPlus, "Import", theme)
                    .tooltip(action_tooltip::<commands::ImportFolder>(mac))
                    .on_click(cx.listener(|this, _, w, cx| this.import_folder(w, cx))),
            );

        let mut body = div()
            .id(if grid { "media-grid" } else { "media-list" })
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col();

        if self.media.is_empty() {
            let hover = theme.hover;
            body = body.child(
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
                            .child("Drop a folder of clips anywhere in the window."),
                    )
                    .child(
                        div()
                            .id("import-empty")
                            .mt_1()
                            .h(px(28.))
                            .px_3()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.bar)
                            .text_size(px(TEXT_SMALL))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child("Import folder…")
                            .child(keycap(import_keys, theme))
                            .on_click(cx.listener(|this, _, w, cx| this.import_folder(w, cx))),
                    ),
            );
        }

        let (cols, cell) = grid_columns(width);
        let thumb_h = (cell * 9.0 / 16.0).round();
        // The grid runs on through the days (each cell names its day), so days with one or
        // two clips leave no gaps; the list puts a heading over each day.
        let mut grid_cells = div()
            .p(px(GRID_PAD))
            .grid()
            .grid_cols(cols as u16)
            .gap(px(GRID_GAP));
        for (day, indices) in groups {
            let n = indices.len();
            let short_day = day_label(&day)
                .split(',')
                .next()
                .unwrap_or_default()
                .to_string();
            if !grid {
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px(px(10.))
                        .pt_3()
                        .pb_1p5()
                        .text_size(px(TEXT_XS))
                        .text_color(theme.text_dim)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_muted)
                                .child(day_label(&day)),
                        )
                        .child(n.to_string()),
                );
            }
            let mut group = div().px_1().flex().flex_col().gap(px(1.));
            for i in indices {
                let item = self.media[i].clone();
                let id = item.id;
                let selected = self.selected_media == Some(id);
                let marks = self.marks.get(&id).copied().unwrap_or_default();
                let rate = self.media_frame_rate(id);
                let marked = marks.mark_in.or(marks.mark_out).map(|_| {
                    let a = marks
                        .mark_in
                        .map_or("start".into(), |t| picture_timecode(t, rate));
                    let b = marks
                        .mark_out
                        .map_or("end".into(), |t| picture_out_timecode(t, rate));
                    format!("{a} – {b}")
                });
                let hover = theme.hover;
                let select = cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    this.select_media(id, cx);
                });
                // The path, the day (the grid shows it without the year) and what the proxy
                // state means for preview.
                let mut tip = format!(
                    "{}\n{} \u{00b7} {}",
                    item.path.display(),
                    day_label(&day),
                    item.proxy_status
                );
                if let Some(m) = &marked {
                    tip.push_str(" \u{00b7} marked ");
                    tip.push_str(m);
                }
                if let Some(help) = crate::library::proxy_status_help(&item.proxy_status) {
                    tip.push('\n');
                    tip.push_str(help);
                }
                let el = if grid {
                    let thumb = self.thumbnail(id, cell, thumb_h, theme);
                    div()
                        .id(("media", id.0))
                        .group("media-cell")
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .cursor_pointer()
                        .child(
                            div()
                                .relative()
                                .rounded(px(4.))
                                .child(thumb)
                                // The frame around a thumbnail: accent when selected.
                                .child(div().absolute().inset_0().rounded(px(3.)).border_1().map(
                                    |d| {
                                        if selected {
                                            d.border_2().border_color(theme.accent)
                                        } else {
                                            d.border_color(theme.border_soft)
                                                .group_hover("media-cell", |s| {
                                                    s.border_color(theme.text_dim)
                                                })
                                        }
                                    },
                                )),
                        )
                        .child(
                            div()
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
                                        .children(fit_name(
                                            &item.name,
                                            f64::from(cell) - 56.0,
                                            NAME_CHAR_W,
                                        )),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .text_size(px(TEXT_XS))
                                        .text_color(theme.text_dim)
                                        .child(short_day.clone()),
                                ),
                        )
                        .tooltip(tooltip(tip, None))
                        .on_mouse_down(MouseButton::Left, select)
                        .into_any_element()
                } else {
                    let thumb = self.thumbnail(id, 64.0, 36.0, theme);
                    let detail = format!(
                        "{} · {}",
                        item.duration.map_or("--:--".into(), short_duration),
                        item.proxy_status
                    );
                    div()
                        .id(("media", id.0))
                        .relative()
                        .flex()
                        .items_center()
                        .gap_2()
                        .py(px(5.))
                        .px_1p5()
                        .rounded(px(4.))
                        .cursor_pointer()
                        .map(|d| {
                            if selected {
                                d.bg(theme.accent_soft)
                            } else {
                                d.hover(move |s| s.bg(hover))
                            }
                        })
                        .when(selected, |d| {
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
                                        .overflow_hidden()
                                        .text_ellipsis()
                                        .whitespace_nowrap()
                                        .text_size(px(TEXT_XS))
                                        .text_color(theme.text_dim)
                                        .child(detail),
                                )
                                .when_some(marked, |d, m| {
                                    d.child(
                                        div()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .font(mono_font())
                                            .text_size(px(TEXT_TINY))
                                            .text_color(theme.accent_text)
                                            .child(m),
                                    )
                                }),
                        )
                        .tooltip(tooltip(tip, None))
                        .on_mouse_down(MouseButton::Left, select)
                        .into_any_element()
                };
                if grid {
                    grid_cells = grid_cells.child(el);
                } else {
                    group = group.child(el);
                }
            }
            if !grid {
                body = body.child(group);
            }
        }
        if grid && count > 0 {
            body = body.child(grid_cells);
        }
        body = body.child(div().h_3().flex_none());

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

#[cfg(test)]
mod tests {
    use super::grid_columns;

    #[test]
    fn the_grid_fills_its_panel() {
        let (cols, cell) = grid_columns(760.0);
        assert_eq!(cols, 4);
        assert!(cell >= 156.0 && cell * 4.0 + 8.0 * 3.0 + 20.0 <= 760.0);
        assert_eq!(grid_columns(100.0).0, 1);
        assert_eq!(grid_columns(1600.0).0, 9);
    }
}
