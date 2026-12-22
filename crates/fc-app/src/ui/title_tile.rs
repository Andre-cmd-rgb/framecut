//! A small picture of the selected title at the top of the Title tab, on the viewer's
//! background. It stands in for the viewer, which doesn't draw titles yet: take it out once
//! it does.

use std::sync::Arc;

use fc_titles::{PixelFormat, Pixels, TitleSpec, render};
use gpui::{RenderImage, Rgba, Window};

use crate::theme::Theme;

pub struct TitleTile {
    /// What the picture was drawn from.
    key: (String, u32, u32, [u8; 3]),
    pub image: Arc<RenderImage>,
    /// Size in the panel.
    pub width: f32,
    pub height: f32,
}

/// The tile's size in a panel `panel` pixels wide: 16:9 between the panel's margins.
fn tile_size(panel: f32) -> (f32, f32) {
    let width = (panel - 24.0).max(16.0).floor();
    (width, (width * 9.0 / 16.0).round())
}

impl TitleTile {
    /// Draws the picture again if the title looks different now. Returns whether it did.
    pub fn update(
        tile: &mut Option<TitleTile>,
        spec: &TitleSpec,
        panel: f32,
        scale: f32,
        theme: &Theme,
        window: &mut Window,
    ) -> bool {
        let (width, height) = tile_size(panel);
        let pixels = |v: f32| (v * scale).round().max(1.0) as u32;
        let background = Rgba::from(theme.viewer_bg);
        let background =
            [background.r, background.g, background.b].map(|c| (c * 255.0).round() as u8);
        let key = (
            spec.appearance_key(),
            pixels(width),
            pixels(height),
            background,
        );
        if tile.as_ref().is_some_and(|t| t.key == key) {
            return false;
        }
        let Some(image) = picture(spec, key.1, key.2, background) else {
            return false;
        };
        let next = TitleTile {
            key,
            image: Arc::new(RenderImage::new(vec![image::Frame::new(image)])),
            width,
            height,
        };
        if let Some(old) = tile.replace(next) {
            old.release(window);
        }
        true
    }

    /// Gives the picture's texture back.
    pub fn release(self, window: &mut Window) {
        // It fails only when the picture was never drawn.
        let _ = window.drop_image(self.image);
    }
}

/// `spec` over `background`, in the BGRA bytes GPUI draws.
fn picture(
    spec: &TitleSpec,
    width: u32,
    height: u32,
    background: [u8; 3],
) -> Option<image::RgbaImage> {
    let title = render(spec, width, height, PixelFormat::Rgba8);
    let Pixels::Rgba8(rgba) = &title.pixels else {
        return None;
    };
    let [r, g, b] = background;
    let mut out = image::RgbaImage::from_pixel(width, height, image::Rgba([b, g, r, 255]));
    let row_bytes = title.width as usize * 4;
    if row_bytes == 0 {
        return Some(out);
    }
    for (y, row) in rgba.chunks_exact(row_bytes).enumerate() {
        for (x, px) in row.as_chunks::<4>().0.iter().enumerate() {
            let (px_x, px_y) = (title.x + x as u32, title.y + y as u32);
            if px[3] == 0 || px_x >= width || px_y >= height {
                continue;
            }
            // The title's colors are already multiplied by its coverage.
            let keep = 255 - u32::from(px[3]);
            let over = |c: u8, back: u8| {
                (u32::from(c) + (u32::from(back) * keep + 127) / 255).min(255) as u8
            };
            out.put_pixel(
                px_x,
                px_y,
                image::Rgba([over(px[2], b), over(px[1], g), over(px[0], r), 255]),
            );
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_titles::{Backing, Color, Template};

    #[test]
    fn the_tile_keeps_the_frames_shape() {
        assert_eq!(tile_size(290.0), (266.0, 150.0));
        assert_eq!(tile_size(0.0), (16.0, 9.0));
    }

    /// Red text on the background, in the byte order GPUI draws, and opaque everywhere.
    #[test]
    fn the_picture_is_the_title_on_the_background() {
        let mut spec = TitleSpec::new(Template::CenteredTitle, ["MMMM"]);
        spec.color = Color::rgb(255, 0, 0);
        spec.shadow = None;
        spec.lines[0].size = Some(0.25);
        let image = picture(&spec, 320, 180, [10, 20, 30]).unwrap();
        assert_eq!(image.dimensions(), (320, 180));
        assert_eq!(image.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert!(image.pixels().all(|p| p.0[3] == 255));
        assert!(image.pixels().any(|p| p.0 == [0, 0, 255, 255]));

        // A half-clear box mixes with what is behind it.
        spec.lines[0].text = "M".into();
        spec.lines[0].size = Some(0.02);
        spec.backing = Some(Backing {
            color: Color::WHITE,
            opacity: 0.5,
            padding_x: 4.0,
            padding_y: 4.0,
            corner_radius: 0.0,
            ..Backing::default()
        });
        let image = picture(&spec, 320, 180, [0, 0, 0]).unwrap();
        let mixed = image
            .pixels()
            .filter(|p| p.0[0] > 100 && p.0[0] < 160)
            .count();
        assert!(mixed > 50, "{mixed}");
        // An empty title is the background alone.
        let empty = TitleSpec::new(Template::LowerThird, [""]);
        let image = picture(&empty, 32, 18, [1, 2, 3]).unwrap();
        assert!(image.pixels().all(|p| p.0 == [3, 2, 1, 255]));
    }
}
