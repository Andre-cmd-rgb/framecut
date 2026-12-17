//! Where the picture goes in the viewer, and how output pixels map to source texels.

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

#[cfg(test)]
mod tests {
    use super::*;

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
