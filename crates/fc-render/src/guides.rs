//! Safe-area guides: thin lines the viewer draws over the picture it presents, and only there.
//! [`ViewerGuides`] says where they are on the picture, [`ViewerGuides::fills`] turns them into
//! rectangles of whole pixels for a target, and [`FillParams`] hands those to
//! [`crate::FILLS_WGSL`].
//!
//! Every white line has a black line on its outside, so that it shows on bright pictures too.

use crate::PixelRect;

/// The guides over one picture.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerGuides {
    /// Bottom first.
    pub rects: Vec<GuideRect>,
    /// A small cross in the middle of the picture.
    pub center_cross: bool,
    /// The color of [`GuideStyle::Selected`] lines, as shown (gamma-encoded, 0–1).
    pub accent: [f32; 3],
    /// How wide lines are in the window's pixels: the window's scale factor.
    pub line: f32,
}

/// A rectangle on the picture, from (0, 0) at its top left to (1, 1) at its bottom right.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GuideRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub style: GuideStyle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideStyle {
    /// Action safe: faint.
    Outer,
    /// Title safe.
    Inner,
    /// What is selected on the picture, in the accent color.
    Selected,
}

/// Opacity of the lines.
const OUTER: f32 = 0.25;
const INNER: f32 = 0.4;
const OUTSIDE: f32 = 0.25;
/// The center cross from end to end, in lines.
const CROSS: i64 = 16;

/// A rectangle of one color to draw over the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fill {
    pub rect: PixelRect,
    /// Premultiplied, as shown.
    pub color: [f32; 4],
}

fn white(opacity: f32) -> [f32; 4] {
    [opacity; 4]
}

const BLACK: [f32; 4] = [0.0, 0.0, 0.0, OUTSIDE];

/// Edges in pixels: left, top, right, bottom.
#[derive(Clone, Copy)]
struct Edges(i64, i64, i64, i64);

/// Collects rectangles, clipped to the target.
struct Fills {
    size: (i64, i64),
    out: Vec<Fill>,
}

impl Fills {
    fn add(&mut self, Edges(x0, y0, x1, y1): Edges, color: [f32; 4]) {
        let (x0, x1) = (x0.max(0), x1.min(self.size.0));
        let (y0, y1) = (y0.max(0), y1.min(self.size.1));
        if x0 < x1 && y0 < y1 {
            // Within the target, whose sides are u32.
            self.out.push(Fill {
                rect: PixelRect {
                    x: x0 as i32,
                    y: y0 as i32,
                    width: (x1 - x0) as u32,
                    height: (y1 - y0) as u32,
                },
                color,
            });
        }
    }

    /// A line `t` wide along the inside of `e`, each pixel of it once.
    fn frame(&mut self, e: Edges, t: i64, color: [f32; 4]) {
        let Edges(x0, y0, x1, y1) = e;
        if x1 - x0 <= 2 * t || y1 - y0 <= 2 * t {
            self.add(e, color);
            return;
        }
        self.add(Edges(x0, y0, x1, y0 + t), color);
        self.add(Edges(x0, y1 - t, x1, y1), color);
        self.add(Edges(x0, y0 + t, x0 + t, y1 - t), color);
        self.add(Edges(x1 - t, y0 + t, x1, y1 - t), color);
    }

    /// The cross in the middle, lines `t` wide, and its outline.
    fn cross(&mut self, t: i64) {
        let (x, y) = ((self.size.0 - t) / 2, (self.size.1 - t) / 2);
        let arm = (CROSS * t - t) / 2;
        let (right, bottom) = (x + t, y + t);
        let color = white(INNER);
        self.add(Edges(x - arm, y, right + arm, bottom), color);
        self.add(Edges(x, y - arm, right, y), color);
        self.add(Edges(x, bottom, right, bottom + arm), color);
        let end = arm + t;
        for (y0, y1) in [(y - t, y), (bottom, bottom + t)] {
            self.add(Edges(x - end, y0, x, y1), BLACK);
            self.add(Edges(right, y0, right + end, y1), BLACK);
        }
        for (x0, x1) in [(x - t, x), (right, right + t)] {
            self.add(Edges(x0, y - end, x1, y - t), BLACK);
            self.add(Edges(x0, bottom + t, x1, bottom + end), BLACK);
        }
        self.add(Edges(x - end, y, x - arm, bottom), BLACK);
        self.add(Edges(right + arm, y, right + end, bottom), BLACK);
        self.add(Edges(x, y - end, right, y - arm), BLACK);
        self.add(Edges(x, bottom + arm, right, bottom + end), BLACK);
    }
}

impl ViewerGuides {
    /// The rectangles to draw, in order, into a target of `size` that shows in a window area
    /// of `window` pixels (the same, or larger when the preview is reduced: lines keep their
    /// width on screen, but are never thinner than a pixel of the target).
    pub fn fills(&self, size: (u32, u32), window: (u32, u32)) -> Vec<Fill> {
        let shrunk = size.0 as f32 / window.0.max(1) as f32;
        let t = ((self.line * shrunk).round() as i64).clamp(1, 64);
        let mut fills = Fills {
            size: (i64::from(size.0), i64::from(size.1)),
            out: Vec::new(),
        };
        // A picture's width past an edge is as good as any place outside.
        let at =
            |v: f32, side: u32| (f64::from(v.clamp(-1.0, 2.0)) * f64::from(side)).round() as i64;
        for r in &self.rects {
            let e = Edges(
                at(r.x0, size.0),
                at(r.y0, size.1),
                at(r.x1, size.0),
                at(r.y1, size.1),
            );
            if e.0 >= e.2 || e.1 >= e.3 {
                continue;
            }
            let opacity = match r.style {
                GuideStyle::Outer => OUTER,
                GuideStyle::Inner => INNER,
                GuideStyle::Selected => {
                    let [r, g, b] = self.accent;
                    fills.frame(e, t, [r, g, b, 1.0]);
                    continue;
                }
            };
            fills.frame(Edges(e.0 - t, e.1 - t, e.2 + t, e.3 + t), t, BLACK);
            fills.frame(e, t, white(opacity));
        }
        if self.center_cross {
            fills.cross(t);
        }
        fills.out
    }
}

/// Rectangles one draw takes at most: the length of the array in `fills.wgsl`.
pub const FILLS_PER_DRAW: usize = 64;

/// The uniform block of [`crate::FILLS_WGSL`], laid out exactly like its `Fills`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FillParams([[f32; 4]; 2 * FILLS_PER_DRAW]);

impl FillParams {
    /// The first [`FILLS_PER_DRAW`] of `fills` for a target of `size`, and the vertices to draw
    /// for them.
    pub fn new(fills: &[Fill], size: (u32, u32)) -> (FillParams, u32) {
        let mut params = [[0.0; 4]; 2 * FILLS_PER_DRAW];
        let x = |v: i64| (2.0 * v as f64 / f64::from(size.0.max(1)) - 1.0) as f32;
        let y = |v: i64| (1.0 - 2.0 * v as f64 / f64::from(size.1.max(1))) as f32;
        let mut vertices = 0;
        for (slot, fill) in params.as_chunks_mut::<2>().0.iter_mut().zip(fills) {
            let r = fill.rect;
            let (left, top) = (i64::from(r.x), i64::from(r.y));
            slot[0] = [
                x(left),
                y(top),
                x(left + i64::from(r.width)),
                y(top + i64::from(r.height)),
            ];
            slot[1] = fill.color;
            vertices += 6;
        }
        (FillParams(params), vertices)
    }

    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: plain f32 array without padding.
        unsafe {
            std::slice::from_raw_parts(self.0.as_ptr() as *const u8, std::mem::size_of::<Self>())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32, style: GuideStyle) -> GuideRect {
        GuideRect {
            x0,
            y0,
            x1,
            y1,
            style,
        }
    }

    fn guides(rects: Vec<GuideRect>) -> ViewerGuides {
        ViewerGuides {
            rects,
            center_cross: false,
            accent: [0.2, 0.6, 1.0],
            line: 1.0,
        }
    }

    /// `fills` drawn over a mid-gray picture, as the shader and its blend state do it; panics
    /// where one of them is outside.
    fn painted(fills: &[Fill], size: (u32, u32)) -> Vec<[f32; 3]> {
        let mut picture = vec![[0.5f32; 3]; (size.0 * size.1) as usize];
        for f in fills {
            assert!(f.rect.width > 0 && f.rect.height > 0, "{f:?}");
            for y in f.rect.y as u32..f.rect.y as u32 + f.rect.height {
                for x in f.rect.x as u32..f.rect.x as u32 + f.rect.width {
                    assert!(x < size.0 && y < size.1, "{f:?}");
                    let p = &mut picture[(y * size.0 + x) as usize];
                    for (p, c) in p.iter_mut().zip(f.color) {
                        *p = c + (1.0 - f.color[3]) * *p;
                    }
                }
            }
        }
        picture
    }

    /// The picture as text: `.` untouched, `#` lighter, `-` darker, `a` the accent.
    fn drawn(g: &ViewerGuides, size: (u32, u32), window: (u32, u32)) -> Vec<String> {
        let picture = painted(&g.fills(size, window), size);
        let sign = |p: &[f32; 3]| match p {
            [r, g, b] if r != g || g != b => 'a',
            [v, ..] if *v > 0.5 => '#',
            [v, ..] if *v < 0.5 => '-',
            _ => '.',
        };
        let rows = picture.chunks_exact(size.0 as usize);
        rows.map(|row| row.iter().map(sign).collect()).collect()
    }

    #[test]
    fn a_white_line_lies_inside_its_rectangle_with_a_black_one_around_it() {
        let (left, right) = (2.0 / 12.0, 10.0 / 12.0);
        let g = guides(vec![rect(left, 0.25, right, 0.75, GuideStyle::Inner)]);
        let want = [
            "............",
            ".----------.",
            ".-########-.",
            ".-#......#-.",
            ".-#......#-.",
            ".-########-.",
            ".----------.",
            "............",
        ];
        assert_eq!(drawn(&g, (12, 8), (12, 8)), want);
    }

    #[test]
    fn the_selected_box_is_the_accent_alone_and_covers_the_margins() {
        let g = guides(vec![
            rect(0.0, 0.0, 1.0, 1.0, GuideStyle::Outer),
            rect(0.25, 0.0, 0.75, 1.0, GuideStyle::Selected),
        ]);
        let want = ["##aaaa##", "#.a..a.#", "#.a..a.#", "##aaaa##"];
        // At the picture's own edge the black line has no room: it is cut off, not moved.
        assert_eq!(drawn(&g, (8, 4), (8, 4)), want);
        let picture = painted(&g.fills((8, 4), (8, 4)), (8, 4));
        assert_eq!(picture[2], [0.2, 0.6, 1.0]);
        assert_eq!(picture[0], [0.625; 3], "white at a quarter over mid gray");
    }

    #[test]
    fn the_cross_is_sixteen_lines_long_and_outlined_once() {
        let g = ViewerGuides {
            center_cross: true,
            ..guides(Vec::new())
        };
        let fills = g.fills((41, 31), (41, 31));
        let picture = painted(&fills, (41, 31));
        let row = |y: usize| &picture[y * 41..(y + 1) * 41];
        let lit = |v: &f32| *v == 0.4 + 0.6 * 0.5;
        let dark = |v: &f32| *v == 0.75 * 0.5;
        // Seven to each side of the middle pixel (20, 15), and the outline one further.
        assert_eq!(row(15).iter().filter(|p| lit(&p[0])).count(), 15);
        assert!(lit(&row(15)[13][0]) && lit(&row(15)[27][0]));
        assert!(dark(&row(15)[12][0]) && dark(&row(15)[28][0]));
        assert!(lit(&row(8)[20][0]) && lit(&row(22)[20][0]));
        assert!(dark(&row(7)[20][0]) && dark(&row(23)[20][0]));
        // No pixel twice: only three values, and as many of each as the shape has.
        let count = |f: &dyn Fn(&f32) -> bool| picture.iter().filter(|p| f(&p[0])).count();
        assert_eq!((count(&lit), count(&dark)), (29, 64));
        assert_eq!(count(&|v| *v != 0.5), 29 + 64);
    }

    #[test]
    fn lines_keep_their_width_on_screen() {
        let inner = |line| ViewerGuides {
            line,
            ..guides(vec![rect(0.1, 0.1, 0.9, 0.9, GuideStyle::Inner)])
        };
        // The black top line, then the white one.
        let heights = |g: &ViewerGuides, size, window| {
            let fills = g.fills(size, window);
            (fills[0].rect.height, fills[4].rect.height)
        };
        assert_eq!(heights(&inner(1.0), (800, 450), (800, 450)), (1, 1));
        assert_eq!(heights(&inner(2.0), (800, 450), (800, 450)), (2, 2));
        assert_eq!(heights(&inner(1.5), (800, 450), (800, 450)), (2, 2));
        // The compositor stretches a reduced picture to the window, lines with it.
        assert_eq!(heights(&inner(4.0), (400, 225), (800, 450)), (2, 2));
        assert_eq!(heights(&inner(1.0), (400, 225), (800, 450)), (1, 1));
    }

    #[test]
    fn odd_rectangles_and_targets_draw_nothing_outside() {
        let styles = [GuideStyle::Outer, GuideStyle::Inner, GuideStyle::Selected];
        let values = [-3.0, 0.0, 0.3, 0.301, 1.0, 7.0, f32::NAN, f32::INFINITY];
        for size in [(1, 1), (2, 1), (3, 40), (40, 3)] {
            for style in styles {
                for a in values {
                    for b in values {
                        let g = ViewerGuides {
                            center_cross: true,
                            line: a,
                            ..guides(vec![rect(a, b, b, 1.0, style), rect(a, a, b, b, style)])
                        };
                        let fills = g.fills(size, size);
                        painted(&fills, size);
                    }
                }
            }
        }
        let empty = guides(vec![rect(0.5, 0.2, 0.5, 0.8, GuideStyle::Selected)]);
        assert_eq!(empty.fills((100, 100), (100, 100)), []);
    }

    #[test]
    fn a_draw_takes_what_fits_in_clip_space() {
        let fill = Fill {
            rect: PixelRect {
                x: 25,
                y: 10,
                width: 50,
                height: 20,
            },
            color: [0.1, 0.2, 0.3, 0.4],
        };
        let (params, vertices) = FillParams::new(&[fill], (100, 40));
        assert_eq!(vertices, 6);
        assert_eq!(params.0[0], [-0.5, 0.5, 0.5, -0.5]);
        assert_eq!(params.0[1], fill.color);
        assert_eq!(params.as_bytes().len(), FILLS_PER_DRAW * 32);
        let (_, vertices) = FillParams::new(&[fill; 70], (100, 40));
        assert_eq!(vertices, 6 * 64);
        // Everything the design asks for at once is one draw.
        let g = ViewerGuides {
            center_cross: true,
            ..guides(vec![
                rect(0.035, 0.035, 0.965, 0.965, GuideStyle::Outer),
                rect(0.05, 0.05, 0.95, 0.95, GuideStyle::Inner),
                rect(0.2, 0.4, 0.8, 0.6, GuideStyle::Selected),
            ])
        };
        assert!(g.fills((1280, 720), (1280, 720)).len() <= FILLS_PER_DRAW);
    }

    #[test]
    fn the_shader_reads_the_parameters_as_they_are_laid_out() {
        let module = naga::front::wgsl::parse_str(crate::FILLS_WGSL).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
        let (_, uniform) = module
            .global_variables
            .iter()
            .find(|(_, var)| var.space == naga::AddressSpace::Uniform)
            .unwrap();
        let size = module.types[uniform.ty].inner.size(module.to_ctx());
        assert_eq!(size as usize, std::mem::size_of::<FillParams>());
        let names: Vec<_> = module.entry_points.iter().map(|e| &e.name).collect();
        assert_eq!(names, ["vs_fill", "fs_fill"]);
    }
}
