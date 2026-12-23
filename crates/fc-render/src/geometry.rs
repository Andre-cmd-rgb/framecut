//! Where the picture goes in the viewer, and how output pixels map to source texels.

/// What the viewer shows around the picture, display-encoded: the same in the native surface as
/// in the panel around it, so that no edge shows between them.
pub const VIEWER_BACKGROUND: [f32; 4] = [0.06, 0.06, 0.065, 1.0];

/// A rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Fits a picture of `image` size (after rotation and pixel aspect) into `area`, centered,
/// keeping its aspect ratio. The result is never larger than the area.
pub fn fit_rect(image: (u32, u32), area: (u32, u32)) -> PixelRect {
    let (iw, ih) = (image.0.max(1) as u64, image.1.max(1) as u64);
    let (aw, ah) = (area.0 as u64, area.1 as u64);
    // Compare aspect ratios exactly in integers.
    let (w, h) = if aw * ih <= ah * iw {
        (aw, (aw * ih + iw / 2) / iw)
    } else {
        ((ah * iw + ih / 2) / ih, ah)
    };
    let (w, h) = (w.min(aw) as u32, h.min(ah) as u32);
    PixelRect {
        x: ((area.0 - w) / 2) as i32,
        y: ((area.1 - h) / 2) as i32,
        width: w,
        height: h,
    }
}

/// Where two pictures go side by side in the middle of `area`, `gutter` pixels apart, left and
/// right: both of one size and of the area's own shape, so that each looks like the one picture
/// that fills the area, only smaller. The shape is exact when it is a simple one, like 16:9:
/// titles then break their lines alike. `None` when there is no room for them.
pub fn side_by_side(area: (u32, u32), gutter: u32) -> Option<[PixelRect; 2]> {
    let room = area.0.checked_sub(gutter)? / 2;
    if room == 0 || area.1 == 0 {
        return None;
    }
    let (width, height) = exact_shape(area, (room, area.1)).unwrap_or_else(|| {
        let fit = fit_rect(area, (room, area.1));
        (fit.width, fit.height.max(1))
    });
    let left = PixelRect {
        x: ((area.0 - gutter - 2 * width) / 2) as i32,
        y: ((area.1 - height) / 2) as i32,
        width,
        height,
    };
    let right = PixelRect {
        x: left.x + (width + gutter) as i32,
        ..left
    };
    Some([left, right])
}

/// The largest size in `room` of exactly the shape of `area`, when that is a simple one, like
/// 16:9: exactness then costs only a few pixels, and titles break their lines alike in both.
pub fn exact_shape(area: (u32, u32), room: (u32, u32)) -> Option<(u32, u32)> {
    let unit = common_divisor(area.0, area.1).max(1);
    let shape = (area.0 / unit, area.1 / unit);
    if shape.0 == 0 || shape.1 == 0 || shape.0 > SIMPLE {
        return None;
    }
    let n = (room.0 / shape.0).min(room.1 / shape.1);
    (n > 0).then_some((n * shape.0, n * shape.1))
}

/// The widest shape, in its smallest whole numbers, that [`exact_shape`] keeps.
const SIMPLE: u32 = 32;

fn common_divisor(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { common_divisor(b, a % b) }
}

/// Affine map from output uv (top-left origin, over the displayed picture) to source
/// texture uv: `u = a·qx + b·qy + tx`, `v = c·qx + d·qy + ty`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UvTransform {
    pub a: f32,
    pub b: f32,
    pub tx: f32,
    pub c: f32,
    pub d: f32,
    pub ty: f32,
}

impl UvTransform {
    /// For a clockwise display `rotation` (0, 90, 180, 270), with the picture occupying
    /// `scale` of the texture (visible size over allocated size, for padded decoder surfaces).
    pub fn new(rotation: u16, scale: (f32, f32)) -> UvTransform {
        let (a, b, tx, c, d, ty) = match rotation % 360 {
            90 => (0.0, 1.0, 0.0, -1.0, 0.0, 1.0),
            180 => (-1.0, 0.0, 1.0, 0.0, -1.0, 1.0),
            270 => (0.0, -1.0, 1.0, 1.0, 0.0, 0.0),
            _ => (1.0, 0.0, 0.0, 0.0, 1.0, 0.0),
        };
        UvTransform {
            a: a * scale.0,
            b: b * scale.0,
            tx: tx * scale.0,
            c: c * scale.1,
            d: d * scale.1,
            ty: ty * scale.1,
        }
    }

    pub fn apply(&self, q: (f32, f32)) -> (f32, f32) {
        (
            self.a * q.0 + self.b * q.1 + self.tx,
            self.c * q.0 + self.d * q.1 + self.ty,
        )
    }
}

/// Where a decoded picture goes in an `area` and how it reads its texture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    /// The displayed picture fitted into the area ([`fit_rect`]).
    pub fit: PixelRect,
    /// Output uv over `fit` to texture uv, for [`crate::build_params`].
    pub uv: UvTransform,
}

/// Places the `visible` part of a `texture`-sized surface (padded decoder surfaces are
/// larger than the picture) into `area`: displayed shape with `pixel_aspect` applied first
/// (anamorphic proxies), then the clockwise `rotation`; uv offset by the visible origin.
pub fn place(
    visible: fc_media::Rect,
    texture: (u32, u32),
    rotation: u16,
    pixel_aspect: (u32, u32),
    area: (u32, u32),
) -> Placement {
    let (w, h) = (visible.width.max(1), visible.height.max(1));
    let (tw, th) = (texture.0.max(1) as f32, texture.1.max(1) as f32);
    let (pn, pd) = (
        u64::from(pixel_aspect.0.max(1)),
        u64::from(pixel_aspect.1.max(1)),
    );
    let square = (((u64::from(w) * pn + pd / 2) / pd).max(1) as u32, h);
    let displayed = if rotation % 180 == 90 {
        (square.1, square.0)
    } else {
        square
    };
    let mut uv = UvTransform::new(rotation, (w as f32 / tw, h as f32 / th));
    uv.tx += visible.x as f32 / tw;
    uv.ty += visible.y as f32 / th;
    Placement {
        fit: fit_rect(displayed, area),
        uv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_pictures_share_the_area_with_a_gutter() {
        let rect = |x, y, width, height| PixelRect {
            x,
            y,
            width,
            height,
        };
        let halves = side_by_side((1920, 1080), 8).unwrap();
        assert_eq!(halves, [rect(12, 274, 944, 531), rect(964, 274, 944, 531)]);
        for area in [(1280, 720), (641, 361), (300, 900), (2000, 90), (12, 3)] {
            for gutter in [0, 1, 8, 9] {
                let [l, r] = side_by_side(area, gutter).unwrap();
                assert_eq!((l.width, l.height, l.y), (r.width, r.height, r.y));
                assert_eq!(r.x - l.x, (l.width + gutter) as i32);
                // In the middle, whole, and of the area's shape to the nearest pixel.
                let after = area.0 as i32 - r.x - r.width as i32;
                let below = area.1 as i32 - l.y - l.height as i32;
                assert!(l.x >= 0 && (0..=1).contains(&(after - l.x)), "{l:?}");
                assert!(l.y >= 0 && (0..=1).contains(&(below - l.y)), "{l:?}");
                let height = f64::from(l.width) * f64::from(area.1) / f64::from(area.0);
                assert!((f64::from(l.height) - height).abs() <= 0.5 || l.height == 1);
            }
        }
        for (area, gutter) in [((8, 8), 8), ((9, 8), 8), ((4, 8), 8), ((0, 0), 0)] {
            assert_eq!(side_by_side(area, gutter), None, "{area:?}");
        }
        assert_eq!(side_by_side((100, 0), 8), None);
        let huge = side_by_side((u32::MAX, u32::MAX), 1).unwrap();
        assert_eq!(huge[0].width, u32::MAX / 2);
    }

    /// Titles are laid out for the shape they are drawn in, and a pixel can move a word to the
    /// next line: the halves of a film's picture have exactly its shape.
    #[test]
    fn halves_of_a_simple_shape_have_exactly_that_shape() {
        for (w, h) in [(16, 9), (4, 3), (3, 2), (1, 1), (9, 16)] {
            for n in 1..300 {
                for gutter in [8, 10, 12, 16] {
                    let Some([half, _]) = side_by_side((w * n, h * n), gutter) else {
                        continue;
                    };
                    let room = (w * n - gutter) / 2;
                    if room < w {
                        continue; // Too small for one of that shape.
                    }
                    assert_eq!(half.width * h, half.height * w, "{w}:{h} x {n}");
                    assert!(room - half.width < w, "as large as fits");
                }
            }
        }
    }

    #[test]
    fn placement_fits_the_displayed_shape_and_reads_the_visible_texels() {
        let rect = |x, y, width, height| fc_media::Rect {
            x,
            y,
            width,
            height,
        };
        // As the Direct3D 11 renderer places a 1920x1080 picture in a 1920x1088 surface.
        let p = place(rect(0, 0, 1920, 1080), (1920, 1088), 0, (1, 1), (1280, 720));
        assert_eq!(p.fit, fit_rect((1920, 1080), (1280, 720)));
        assert_eq!(p.uv, UvTransform::new(0, (1.0, 1080.0 / 1088.0)));
        // Anamorphic 4:3 stored as 1440x1080 with 4:3 pixels, then rotated.
        let p = place(
            rect(0, 0, 1440, 1080),
            (1440, 1088),
            90,
            (4, 3),
            (1000, 1000),
        );
        assert_eq!(p.fit, fit_rect((1080, 1920), (1000, 1000)));
        // A visible origin moves every corner by it, for each rotation.
        for rotation in [0, 90, 180, 270] {
            let p = place(
                rect(16, 8, 1920, 1080),
                (1952, 1104),
                rotation,
                (1, 1),
                (640, 360),
            );
            let mut corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
                .map(|q| p.uv.apply(q))
                .map(|(u, v)| ((u * 1952.0).round() as i32, (v * 1104.0).round() as i32));
            corners.sort();
            assert_eq!(
                corners,
                [(16, 8), (16, 1088), (1936, 8), (1936, 1088)],
                "{rotation}"
            );
        }
    }

    #[test]
    fn fits_landscape_and_portrait() {
        assert_eq!(
            fit_rect((3840, 2160), (1000, 1000)),
            PixelRect {
                x: 0,
                y: 218,
                width: 1000,
                height: 563
            }
        );
        assert_eq!(
            fit_rect((2160, 3840), (1600, 900)),
            PixelRect {
                x: 547,
                y: 0,
                width: 506,
                height: 900
            }
        );
        assert_eq!(
            fit_rect((1920, 1080), (1920, 1080)),
            PixelRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(fit_rect((1920, 1080), (0, 0)).width, 0);
    }

    #[test]
    fn rotations_map_corners() {
        // Displayed top-left corner comes from these source corners.
        let corner = |r| UvTransform::new(r, (1.0, 1.0)).apply((0.0, 0.0));
        assert_eq!(corner(0), (0.0, 0.0));
        assert_eq!(corner(90), (0.0, 1.0)); // source bottom-left
        assert_eq!(corner(180), (1.0, 1.0));
        assert_eq!(corner(270), (1.0, 0.0)); // source top-right
        // Displayed top-right for 90: source top-left.
        assert_eq!(
            UvTransform::new(90, (1.0, 1.0)).apply((1.0, 0.0)),
            (0.0, 0.0)
        );
    }

    #[test]
    fn padding_scales_uv() {
        let t = UvTransform::new(0, (1.0, 1080.0 / 1088.0));
        let (_, v) = t.apply((0.0, 1.0));
        assert!((v - 1080.0 / 1088.0).abs() < 1e-6);
    }

    #[test]
    fn rotated_corners_stay_inside_the_visible_picture() {
        // A 1920x1080 picture in a 1920x1088 decoder surface: every rotation maps the
        // displayed corners onto the visible picture's corners, never into the padding.
        let (sx, sy) = (1.0, 1080.0 / 1088.0);
        let visible = [(0.0, 0.0), (sx, 0.0), (0.0, sy), (sx, sy)];
        for rotation in [0, 90, 180, 270, 450] {
            let t = UvTransform::new(rotation, (sx, sy));
            let mut hit: Vec<(f32, f32)> = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
                .map(|q| t.apply(q))
                .to_vec();
            hit.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mut want = visible.to_vec();
            want.sort_by(|a, b| a.partial_cmp(b).unwrap());
            for (h, w) in hit.iter().zip(&want) {
                assert!(
                    (h.0 - w.0).abs() < 1e-6 && (h.1 - w.1).abs() < 1e-6,
                    "{rotation}: {hit:?}"
                );
            }
        }
        // 90° clockwise: the displayed top row is the source's left column, read upward.
        let t = UvTransform::new(90, (sx, sy));
        assert_eq!(t.apply((0.0, 0.0)), (0.0, sy));
        assert_eq!(t.apply((1.0, 0.0)), (0.0, 0.0));
    }
}
