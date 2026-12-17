//! Rasterization to premultiplied RGBA in Rec.709 display space.
//!
//! The compositor blends a title over the graded picture with display-encoded values:
//! `out = title + (1 - title_alpha) * picture`. Blending encoded values darkens and thins
//! antialiased edges compared with blending light, so edge coverage is adjusted here: each
//! edge pixel gets the alpha that makes a display-space blend emit the same light as a
//! linear-light blend would. Over an opaque box the background is known exactly; where the
//! picture shows through, the adjustment assumes a contrasting picture (dark under light
//! text, light under dark text), which is where edge quality is most visible. One alpha
//! serves all three channels, so it is computed on luma: exact for neutral colors, close
//! for others. Opacity (box and shadow opacity, fades) stays a plain display-space mix,
//! like clip opacity.
//!
//! Coverage is the exact area of each pixel covered by the outline, with no hinting, so the
//! same title at 1080p and 4K is the same picture.

use ab_glyph_rasterizer::{Point, Rasterizer, point};
use skrifa::outline::OutlinePen;

use crate::font::{Face, bundled_fonts, instance_of};
use crate::layout::{Rect, TitleLayout, layout};
use crate::spec::{Color, TitleSpec};
use crate::transfer::{decode, encode};

/// Sample format of a rendered title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 8 bits per channel, RGBA order.
    Rgba8,
    /// 16 bits per channel (unsigned normalized), RGBA order.
    Rgba16,
}

impl PixelFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            PixelFormat::Rgba8 => 4,
            PixelFormat::Rgba16 => 8,
        }
    }
}

/// Pixel storage of a [`TitleImage`], rows top to bottom, no padding.
#[derive(Clone, PartialEq, Eq)]
pub enum Pixels {
    Rgba8(Vec<u8>),
    Rgba16(Vec<u16>),
}

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Pixels::Rgba8(v) => write!(f, "Rgba8({} samples)", v.len()),
            Pixels::Rgba16(v) => write!(f, "Rgba16({} samples)", v.len()),
        }
    }
}

/// A rendered title: premultiplied, display-encoded Rec.709 RGBA covering only the part of
/// the frame the title touches (`x, y, width, height`). Everything outside is transparent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleImage {
    pub frame_width: u32,
    pub frame_height: u32,
    /// Left edge of the stored pixels in the frame.
    pub x: u32,
    /// Top edge of the stored pixels in the frame.
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
}

impl TitleImage {
    fn empty(frame_width: u32, frame_height: u32, format: PixelFormat) -> TitleImage {
        TitleImage {
            frame_width,
            frame_height,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            pixels: match format {
                PixelFormat::Rgba8 => Pixels::Rgba8(Vec::new()),
                PixelFormat::Rgba16 => Pixels::Rgba16(Vec::new()),
            },
        }
    }

    pub fn format(&self) -> PixelFormat {
        match self.pixels {
            Pixels::Rgba8(_) => PixelFormat::Rgba8,
            Pixels::Rgba16(_) => PixelFormat::Rgba16,
        }
    }

    /// True if the title draws nothing.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Size of the pixel data in bytes.
    pub fn byte_len(&self) -> usize {
        self.width as usize * self.height as usize * self.format().bytes_per_pixel()
    }

    /// The premultiplied RGBA value at frame pixel (`fx`, `fy`), as fractions of full scale.
    pub fn pixel(&self, fx: u32, fy: u32) -> [f32; 4] {
        if fx < self.x || fy < self.y || fx >= self.x + self.width || fy >= self.y + self.height {
            return [0.0; 4];
        }
        let i = ((fy - self.y) as usize * self.width as usize + (fx - self.x) as usize) * 4;
        match &self.pixels {
            Pixels::Rgba8(p) => std::array::from_fn(|c| f32::from(p[i + c]) / 255.0),
            Pixels::Rgba16(p) => std::array::from_fn(|c| f32::from(p[i + c]) / 65535.0),
        }
    }

    /// The frame-pixel bounds `[x0, y0, x1, y1)` of pixels that aren't fully transparent.
    pub fn visible_bounds(&self) -> Option<[u32; 4]> {
        let mut bounds: Option<[u32; 4]> = None;
        for y in 0..self.height {
            for x in 0..self.width {
                let i = (y as usize * self.width as usize + x as usize) * 4 + 3;
                let visible = match &self.pixels {
                    Pixels::Rgba8(p) => p[i] > 0,
                    Pixels::Rgba16(p) => p[i] > 0,
                };
                if visible {
                    let (fx, fy) = (self.x + x, self.y + y);
                    bounds = Some(match bounds {
                        None => [fx, fy, fx + 1, fy + 1],
                        Some([x0, y0, x1, y1]) => {
                            [x0.min(fx), y0.min(fy), x1.max(fx + 1), y1.max(fy + 1)]
                        }
                    });
                }
            }
        }
        bounds
    }
}

/// The largest frame width or height titles render for (16K is 15360 by 8640). Larger
/// frames get an empty image rather than gigabytes of glyph buffers.
pub const MAX_FRAME_SIDE: u32 = 16384;

/// Lays out and renders `spec` for a `width` by `height` frame.
pub fn render(spec: &TitleSpec, width: u32, height: u32, format: PixelFormat) -> TitleImage {
    let layout = layout(spec, width, height);
    render_layout(spec, &layout, width, height, format)
}

/// Renders a layout made by [`layout`] for a frame with the same aspect ratio. `spec`
/// supplies the backing and shadow.
pub fn render_layout(
    spec: &TitleSpec,
    layout: &TitleLayout,
    width: u32,
    height: u32,
    format: PixelFormat,
) -> TitleImage {
    if width == 0
        || height == 0
        || width > MAX_FRAME_SIDE
        || height > MAX_FRAME_SIDE
        || layout.lines.is_empty()
    {
        return TitleImage::empty(width, height, format);
    }
    let px = height as f32;

    // Glyph outlines in frame pixels, one layer per line.
    let mut lines: Vec<LineLayer> = Vec::new();
    let mut faces: Vec<Face> = Vec::new();
    let mut text_bounds = IRect::EMPTY;
    for line in &layout.lines {
        let mut layer = LineLayer::new(line.color);
        // Snap baselines to the pixel grid so horizontal strokes stay crisp; the shift is
        // at most half a pixel.
        let baseline = (line.baseline * px).round();
        for g in &line.glyphs {
            // A damaged layout may name a font that isn't bundled: skip the glyph.
            if g.font >= bundled_fonts().len() {
                continue;
            }
            let (weight, optical_size) = instance_of(g.font, line.weight, line.optical_size);
            let found = faces.iter().position(|f| {
                f.font == g.font && f.weight == weight && f.optical_size == optical_size
            });
            let face = match found {
                Some(i) => &faces[i],
                None => {
                    faces.push(Face::new(g.font, weight, optical_size));
                    &faces[faces.len() - 1]
                }
            };
            let scale = line.size * px / face.units_per_em;
            let mut pen = PathPen::new(scale, g.x * px, baseline + g.dy * px);
            if !face.draw(g.id, &mut pen) || pen.segments.is_empty() {
                continue;
            }
            let rect = pen.pixel_rect();
            layer.rect = layer.rect.union(rect);
            layer.glyphs.push(GlyphPath {
                segments: pen.segments,
                rect,
            });
        }
        if !layer.glyphs.is_empty() {
            text_bounds = text_bounds.union(layer.rect);
            lines.push(layer);
        }
    }

    let backing = spec
        .backing
        .as_ref()
        .zip(layout.backing)
        .map(|(b, rect)| BoxLayer::new(b, rect, px));
    let shadow = spec
        .shadow
        .as_ref()
        .map(|s| ShadowLayer::new(s, px))
        .filter(|s| s.opacity > 0.0);

    // The pixels the title touches, clipped to the frame.
    let mut bounds = text_bounds;
    if let Some(b) = &backing {
        bounds = bounds.union(b.rect);
    }
    if let Some(s) = &shadow {
        bounds = bounds.union(s.reach(text_bounds));
    }
    let bounds = bounds.intersect(IRect {
        x0: 0,
        y0: 0,
        x1: width as i32,
        y1: height as i32,
    });
    if bounds.is_empty() {
        return TitleImage::empty(width, height, format);
    }
    let (w, h) = (bounds.width() as usize, bounds.height() as usize);

    // Coverage of each line over the pixels it touches, so memory follows the text's area
    // however many lines and colors there are.
    let mut raster = Rasterizer::new(0, 0);
    for layer in &mut lines {
        layer.rect = layer.rect.intersect(bounds);
        if layer.rect.is_empty() {
            layer.rect = IRect::EMPTY;
            continue;
        }
        layer.coverage = vec![0.0; layer.rect.area()];
        for glyph in &layer.glyphs {
            rasterize(
                &mut raster,
                &glyph.segments,
                glyph.rect,
                layer.rect,
                &mut layer.coverage,
            );
        }
        for c in &mut layer.coverage {
            *c = clean(*c);
        }
        layer.glyphs = Vec::new();
    }

    // Composite bottom to top in display space: box, shadow, then the lines in order.
    let mut out = vec![[0.0f32; 4]; w * h];
    if let Some(b) = &backing {
        let contrast = contrasting(b.luma);
        let contrast_linear = decode(contrast);
        let coverage = b.coverage(&mut raster, bounds);
        for (px, &c) in out.iter_mut().zip(&coverage) {
            if c > 0.0 {
                let alpha = adjust(c, b.luma, b.linear, contrast, contrast_linear) * b.opacity;
                over(px, b.color, alpha);
            }
        }
    }
    if let Some(s) = &shadow {
        let coverage = s.coverage(&lines, bounds);
        for (px, &c) in out.iter_mut().zip(&coverage) {
            if c > 0.0 {
                over(px, s.color, c * s.opacity);
            }
        }
    }
    let mut bg_cache = (f32::NAN, 0.0f32);
    for layer in &lines {
        let r = layer.rect;
        if r.is_empty() {
            continue;
        }
        let lw = r.width() as usize;
        let (ox, oy) = ((r.x0 - bounds.x0) as usize, (r.y0 - bounds.y0) as usize);
        for (j, &c) in layer.coverage.iter().enumerate() {
            if c <= 0.0 {
                continue;
            }
            let i = (oy + j / lw) * w + ox + j % lw;
            let px = &mut out[i];
            // What lies under this edge: the title's own layers over an assumed
            // contrasting picture.
            let under = luma([px[0], px[1], px[2]]);
            let bg = (under + (1.0 - px[3]) * contrasting(layer.luma)).clamp(0.0, 1.0);
            if bg != bg_cache.0 {
                bg_cache = (bg, decode(bg));
            }
            let alpha = adjust(c, layer.luma, layer.linear, bg, bg_cache.1);
            over(px, layer.color, alpha);
        }
    }

    // Quantize, keeping every color sample at or below its alpha (premultiplied).
    let mut samples = out.iter().flat_map(|px| {
        let a = px[3].clamp(0.0, 1.0);
        [px[0].min(a), px[1].min(a), px[2].min(a), a]
    });
    let pixels = match format {
        PixelFormat::Rgba8 => {
            Pixels::Rgba8(samples.by_ref().map(|v| quantize(v, 255.0) as u8).collect())
        }
        PixelFormat::Rgba16 => Pixels::Rgba16(
            samples
                .by_ref()
                .map(|v| quantize(v, 65535.0) as u16)
                .collect(),
        ),
    };
    TitleImage {
        frame_width: width,
        frame_height: height,
        x: bounds.x0 as u32,
        y: bounds.y0 as u32,
        width: w as u32,
        height: h as u32,
        pixels,
    }
}

/// Composites `color` at `alpha` over the premultiplied pixel `px` (display space).
fn over(px: &mut [f32; 4], color: [f32; 3], alpha: f32) {
    for k in 0..3 {
        px[k] = color[k] * alpha + px[k] * (1.0 - alpha);
    }
    px[3] = alpha + px[3] * (1.0 - alpha);
}

fn quantize(v: f32, max: f32) -> f32 {
    (v.clamp(0.0, 1.0) * max + 0.5).floor()
}

/// Converts a pixel coordinate to an integer kept far from `i32` overflow, whatever the
/// layout. NaN becomes 0.
fn to_int(v: f32) -> i32 {
    v.clamp(-16_777_216.0, 16_777_216.0) as i32
}

/// Rec.709 luma of display-encoded RGB.
fn luma(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

/// The background an edge is judged against when the picture under it is unknown.
fn contrasting(luma: f32) -> f32 {
    if luma >= 0.5 { 0.0 } else { 1.0 }
}

/// The alpha that makes a display-space blend of `fg` over `bg` emit the light of a
/// linear-light blend with coverage `c`. `fg` and `bg` are display-encoded lumas; `*_linear`
/// their decoded values.
pub(crate) fn adjust(c: f32, fg: f32, fg_linear: f32, bg: f32, bg_linear: f32) -> f32 {
    if c <= 0.0 {
        return 0.0;
    }
    if c >= 1.0 {
        return 1.0;
    }
    let d = fg - bg;
    if d.abs() < 1.0 / 64.0 {
        // Too little contrast for the edge to show either way.
        return c;
    }
    let mixed = encode(c * fg_linear + (1.0 - c) * bg_linear);
    ((mixed - bg) / d).clamp(0.0, 1.0)
}

/// Removes accumulation noise so empty and solid pixels are exactly 0 and 1.
fn clean(c: f32) -> f32 {
    let c = c.abs().min(1.0);
    if c < 1e-5 {
        0.0
    } else if c > 1.0 - 1e-5 {
        1.0
    } else {
        c
    }
}

/// One line of text: its outlines, then its coverage over `rect`.
struct LineLayer {
    color: [f32; 3],
    luma: f32,
    linear: f32,
    glyphs: Vec<GlyphPath>,
    rect: IRect,
    coverage: Vec<f32>,
}

impl LineLayer {
    fn new(color: Color) -> LineLayer {
        let rgb = color.to_f32();
        let luma = luma(rgb);
        LineLayer {
            color: rgb,
            luma,
            linear: decode(luma),
            glyphs: Vec::new(),
            rect: IRect::EMPTY,
            coverage: Vec::new(),
        }
    }
}

struct GlyphPath {
    segments: Vec<Segment>,
    rect: IRect,
}

#[derive(Clone, Copy)]
enum Segment {
    Line(Point, Point),
    Quad(Point, Point, Point),
    Cubic(Point, Point, Point, Point),
}

/// Integer pixel rectangle, half-open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl IRect {
    const EMPTY: IRect = IRect {
        x0: i32::MAX,
        y0: i32::MAX,
        x1: i32::MIN,
        y1: i32::MIN,
    };

    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn width(&self) -> i32 {
        (self.x1 - self.x0).max(0)
    }

    fn height(&self) -> i32 {
        (self.y1 - self.y0).max(0)
    }

    fn area(&self) -> usize {
        self.width() as usize * self.height() as usize
    }

    fn union(&self, o: IRect) -> IRect {
        if o.is_empty() {
            return *self;
        }
        if self.is_empty() {
            return o;
        }
        IRect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }

    fn intersect(&self, o: IRect) -> IRect {
        IRect {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        }
    }

    fn expand(&self, by: i32) -> IRect {
        IRect {
            x0: self.x0 - by,
            y0: self.y0 - by,
            x1: self.x1 + by,
            y1: self.y1 + by,
        }
    }

    fn translate(&self, dx: i32, dy: i32) -> IRect {
        IRect {
            x0: self.x0 + dx,
            y0: self.y0 + dy,
            x1: self.x1 + dx,
            y1: self.y1 + dy,
        }
    }
}

/// Converts an outline from font units (y up) to frame pixels (y down) and records it.
struct PathPen {
    scale: f32,
    origin: (f32, f32),
    segments: Vec<Segment>,
    start: Point,
    current: Point,
    min: Point,
    max: Point,
}

impl PathPen {
    fn new(scale: f32, x: f32, y: f32) -> PathPen {
        PathPen {
            scale,
            origin: (x, y),
            segments: Vec::new(),
            start: point(x, y),
            current: point(x, y),
            min: point(f32::INFINITY, f32::INFINITY),
            max: point(f32::NEG_INFINITY, f32::NEG_INFINITY),
        }
    }

    fn map(&mut self, x: f32, y: f32) -> Point {
        let p = point(
            self.origin.0 + x * self.scale,
            self.origin.1 - y * self.scale,
        );
        self.min = point(self.min.x.min(p.x), self.min.y.min(p.y));
        self.max = point(self.max.x.max(p.x), self.max.y.max(p.y));
        p
    }

    /// Pixels the outline can touch, with a pixel of margin for the rasterizer.
    fn pixel_rect(&self) -> IRect {
        IRect {
            x0: to_int(self.min.x.floor()) - 1,
            y0: to_int(self.min.y.floor()) - 1,
            x1: to_int(self.max.x.ceil()) + 1,
            y1: to_int(self.max.y.ceil()) + 1,
        }
    }

    fn close_contour(&mut self) {
        if self.current != self.start {
            self.segments.push(Segment::Line(self.current, self.start));
            self.current = self.start;
        }
    }
}

impl OutlinePen for PathPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.close_contour();
        self.start = self.map(x, y);
        self.current = self.start;
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let p = self.map(x, y);
        self.segments.push(Segment::Line(self.current, p));
        self.current = p;
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        let c = self.map(cx0, cy0);
        let p = self.map(x, y);
        self.segments.push(Segment::Quad(self.current, c, p));
        self.current = p;
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        let c0 = self.map(cx0, cy0);
        let c1 = self.map(cx1, cy1);
        let p = self.map(x, y);
        self.segments.push(Segment::Cubic(self.current, c0, c1, p));
        self.current = p;
    }

    fn close(&mut self) {
        self.close_contour();
    }
}

/// Rasterizes `segments` (frame pixels) within `rect` and adds the coverage into `plane`,
/// which covers `bounds`.
fn rasterize(
    raster: &mut Rasterizer,
    segments: &[Segment],
    rect: IRect,
    bounds: IRect,
    plane: &mut [f32],
) {
    let visible = rect.intersect(bounds);
    if visible.is_empty() {
        return;
    }
    let (rw, rh) = (rect.width() as usize, rect.height() as usize);
    raster.reset(rw, rh);
    let (ox, oy) = (rect.x0 as f32, rect.y0 as f32);
    let local = |p: Point| point(p.x - ox, p.y - oy);
    for s in segments {
        match *s {
            Segment::Line(a, b) => raster.draw_line(local(a), local(b)),
            Segment::Quad(a, b, c) => flatten_quad(raster, local(a), local(b), local(c)),
            Segment::Cubic(a, b, c, d) => {
                flatten_cubic(raster, local(a), local(b), local(c), local(d))
            }
        }
    }
    let plane_w = bounds.width() as usize;
    raster.for_each_pixel_2d(|x, y, c| {
        let (fx, fy) = (rect.x0 + x as i32, rect.y0 + y as i32);
        if c != 0.0 && fx >= visible.x0 && fx < visible.x1 && fy >= visible.y0 && fy < visible.y1 {
            let i = (fy - bounds.y0) as usize * plane_w + (fx - bounds.x0) as usize;
            plane[i] += c.abs().min(1.0);
        }
    });
}

/// Largest distance (pixels) between a curve and the lines that replace it. The
/// rasterizer's own flattening allows about 0.15 px, which visibly flattens curves at
/// caption sizes.
const FLATNESS: f32 = 0.02;

fn flatten_quad(raster: &mut Rasterizer, p0: Point, p1: Point, p2: Point) {
    // With n uniform steps the chord error is |p0 - 2 p1 + p2| / (4 n²).
    let d = point(p0.x - 2.0 * p1.x + p2.x, p0.y - 2.0 * p1.y + p2.y);
    let dev = (d.x * d.x + d.y * d.y).sqrt();
    let n = ((dev / (4.0 * FLATNESS)).sqrt().ceil() as usize).clamp(1, 256);
    let mut prev = p0;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        let p = if i == n {
            p2
        } else {
            point(
                u * u * p0.x + 2.0 * u * t * p1.x + t * t * p2.x,
                u * u * p0.y + 2.0 * u * t * p1.y + t * t * p2.y,
            )
        };
        raster.draw_line(prev, p);
        prev = p;
    }
}

fn flatten_cubic(raster: &mut Rasterizer, p0: Point, p1: Point, p2: Point, p3: Point) {
    // The second derivative is at most 6 max(|p0 - 2 p1 + p2|, |p1 - 2 p2 + p3|), and the
    // chord error of n uniform steps at most an eighth of that over n².
    let norm = |x: f32, y: f32| (x * x + y * y).sqrt();
    let dev = norm(p0.x - 2.0 * p1.x + p2.x, p0.y - 2.0 * p1.y + p2.y)
        .max(norm(p1.x - 2.0 * p2.x + p3.x, p1.y - 2.0 * p2.y + p3.y));
    let n = ((0.75 * dev / FLATNESS).sqrt().ceil() as usize).clamp(1, 512);
    let mut prev = p0;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        let p = if i == n {
            p3
        } else {
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            point(
                a * p0.x + b * p1.x + c * p2.x + d * p3.x,
                a * p0.y + b * p1.y + c * p2.y + d * p3.y,
            )
        };
        raster.draw_line(prev, p);
        prev = p;
    }
}

struct BoxLayer {
    rect: IRect,
    radius: f32,
    color: [f32; 3],
    luma: f32,
    linear: f32,
    opacity: f32,
}

impl BoxLayer {
    fn new(backing: &crate::spec::Backing, rect: Rect, px: f32) -> BoxLayer {
        let r = rect.to_pixels(px as u32);
        let rect = IRect {
            x0: to_int(r.x0.round()),
            y0: to_int(r.y0.round()),
            x1: to_int(r.x1.round()),
            y1: to_int(r.y1.round()),
        };
        let color = backing.color.to_f32();
        let luma = luma(color);
        let radius = if backing.corner_radius.is_finite() {
            (backing.corner_radius * px)
                .max(0.0)
                .min(0.5 * rect.width().min(rect.height()) as f32)
        } else {
            0.0
        };
        BoxLayer {
            rect,
            radius,
            color,
            luma,
            linear: decode(luma),
            opacity: if backing.opacity.is_finite() {
                backing.opacity.clamp(0.0, 1.0)
            } else {
                1.0
            },
        }
    }

    fn coverage(&self, raster: &mut Rasterizer, bounds: IRect) -> Vec<f32> {
        let (w, h) = (bounds.width() as usize, bounds.height() as usize);
        let mut plane = vec![0.0f32; w * h];
        let visible = self.rect.intersect(bounds);
        if visible.is_empty() {
            return plane;
        }
        if self.radius < 0.5 {
            for y in visible.y0..visible.y1 {
                let row = (y - bounds.y0) as usize * w;
                plane[row + (visible.x0 - bounds.x0) as usize
                    ..row + (visible.x1 - bounds.x0) as usize]
                    .fill(1.0);
            }
            return plane;
        }
        // A rounded rectangle: straight sides and cubic quarter circles.
        let (x0, y0, x1, y1) = (
            self.rect.x0 as f32,
            self.rect.y0 as f32,
            self.rect.x1 as f32,
            self.rect.y1 as f32,
        );
        let r = self.radius;
        let k = r * 0.552_284_8;
        let p = point;
        let segments = [
            Segment::Line(p(x0 + r, y0), p(x1 - r, y0)),
            Segment::Cubic(
                p(x1 - r, y0),
                p(x1 - r + k, y0),
                p(x1, y0 + r - k),
                p(x1, y0 + r),
            ),
            Segment::Line(p(x1, y0 + r), p(x1, y1 - r)),
            Segment::Cubic(
                p(x1, y1 - r),
                p(x1, y1 - r + k),
                p(x1 - r + k, y1),
                p(x1 - r, y1),
            ),
            Segment::Line(p(x1 - r, y1), p(x0 + r, y1)),
            Segment::Cubic(
                p(x0 + r, y1),
                p(x0 + r - k, y1),
                p(x0, y1 - r + k),
                p(x0, y1 - r),
            ),
            Segment::Line(p(x0, y1 - r), p(x0, y0 + r)),
            Segment::Cubic(
                p(x0, y0 + r),
                p(x0, y0 + r - k),
                p(x0 + r - k, y0),
                p(x0 + r, y0),
            ),
        ];
        rasterize(raster, &segments, self.rect.expand(1), bounds, &mut plane);
        for c in &mut plane {
            *c = clean(*c);
        }
        plane
    }
}

struct ShadowLayer {
    color: [f32; 3],
    opacity: f32,
    offset: (i32, i32),
    /// Radii of three box blurs approximating the Gaussian.
    radii: [usize; 3],
}

impl ShadowLayer {
    fn new(shadow: &crate::spec::Shadow, px: f32) -> ShadowLayer {
        let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
        let sigma = (finite(shadow.blur) * px).clamp(0.0, 512.0);
        ShadowLayer {
            color: shadow.color.to_f32(),
            opacity: finite(shadow.opacity).clamp(0.0, 1.0),
            offset: (
                (finite(shadow.offset_x) * px)
                    .clamp(-4096.0, 4096.0)
                    .round() as i32,
                (finite(shadow.offset_y) * px)
                    .clamp(-4096.0, 4096.0)
                    .round() as i32,
            ),
            radii: box_blur_radii(sigma),
        }
    }

    /// Pixels the shadow of text within `text` can reach.
    fn reach(&self, text: IRect) -> IRect {
        if text.is_empty() {
            return text;
        }
        let spread: usize = self.radii.iter().sum();
        text.translate(self.offset.0, self.offset.1)
            .expand(spread as i32 + 1)
    }

    /// The shadow's coverage over `bounds`: the lines' coverage, moved and blurred.
    fn coverage(&self, lines: &[LineLayer], bounds: IRect) -> Vec<f32> {
        let (w, h) = (bounds.width() as usize, bounds.height() as usize);
        let mut plane = vec![0.0f32; w * h];
        let (dx, dy) = self.offset;
        for layer in lines {
            let r = layer.rect;
            if r.is_empty() {
                continue;
            }
            let lw = r.width() as usize;
            let target = r.translate(dx, dy).intersect(bounds);
            for y in target.y0..target.y1 {
                let src = (y - dy - r.y0) as usize * lw;
                let dst = (y - bounds.y0) as usize * w;
                for x in target.x0..target.x1 {
                    plane[dst + (x - bounds.x0) as usize] +=
                        layer.coverage[src + (x - dx - r.x0) as usize];
                }
            }
        }
        for c in &mut plane {
            *c = c.min(1.0);
        }
        let mut scratch = vec![0.0f32; w * h];
        for &r in &self.radii {
            if r == 0 {
                continue;
            }
            box_blur_rows(&plane, &mut scratch, w, h, r);
            box_blur_columns(&scratch, &mut plane, w, h, r);
        }
        for c in &mut plane {
            *c = clean(*c);
        }
        plane
    }
}

/// Radii of three successive box blurs whose combination approximates a Gaussian with
/// standard deviation `sigma` (pixels).
fn box_blur_radii(sigma: f32) -> [usize; 3] {
    if sigma < 0.5 {
        return [0; 3];
    }
    let n = 3.0f32;
    let ideal = (12.0 * sigma * sigma / n + 1.0).sqrt();
    let mut lower = ideal.floor() as i32;
    if lower % 2 == 0 {
        lower -= 1;
    }
    let upper = lower + 2;
    let l = lower as f32;
    let m = ((12.0 * sigma * sigma - n * l * l - 4.0 * n * l - 3.0 * n) / (-4.0 * l - 4.0)).round()
        as i32;
    std::array::from_fn(|i| {
        let size = if (i as i32) < m { lower } else { upper };
        ((size - 1) / 2).max(0) as usize
    })
}

fn box_blur_rows(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f32;
    for y in 0..h {
        let row = &src[y * w..(y + 1) * w];
        let out = &mut dst[y * w..(y + 1) * w];
        let mut sum: f32 = row[..r.min(w)].iter().sum();
        for x in 0..w {
            if x + r < w {
                sum += row[x + r];
            }
            out[x] = sum * norm;
            if x >= r {
                sum -= row[x - r];
            }
        }
    }
}

fn box_blur_columns(src: &[f32], dst: &mut [f32], w: usize, h: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f32;
    let mut sums = vec![0.0f32; w];
    for y in 0..r.min(h) {
        for (s, v) in sums.iter_mut().zip(&src[y * w..(y + 1) * w]) {
            *s += v;
        }
    }
    for y in 0..h {
        if y + r < h {
            for (s, v) in sums.iter_mut().zip(&src[(y + r) * w..(y + r + 1) * w]) {
                *s += v;
            }
        }
        for (o, s) in dst[y * w..(y + 1) * w].iter_mut().zip(&sums) {
            *o = s * norm;
        }
        if y >= r {
            for (s, v) in sums.iter_mut().zip(&src[(y - r) * w..(y - r + 1) * w]) {
                *s -= v;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::font::INTER;
    use crate::spec::{Backing, SafeArea, Shadow, Template};

    fn white_on_nothing(text: &str, size: f32) -> TitleSpec {
        let mut spec = TitleSpec::new(Template::CenteredTitle, [text]);
        spec.lines[0].size = Some(size);
        spec.shadow = None;
        spec
    }

    /// Area enclosed by the finely flattened outline (shoelace formula, pixels²) and the
    /// outline's length (pixels).
    fn outline_area(segments: &[Segment]) -> (f64, f64) {
        let mut area = 0.0f64;
        let mut length = 0.0f64;
        let mut edge = |a: Point, b: Point| {
            area += f64::from(a.x) * f64::from(b.y) - f64::from(b.x) * f64::from(a.y);
            length += f64::from((b.x - a.x).hypot(b.y - a.y));
        };
        for s in segments {
            match *s {
                Segment::Line(a, b) => edge(a, b),
                Segment::Quad(a, c, b) => {
                    let mut prev = a;
                    for i in 1..=64 {
                        let t = i as f32 / 64.0;
                        let u = 1.0 - t;
                        let p = point(
                            u * u * a.x + 2.0 * u * t * c.x + t * t * b.x,
                            u * u * a.y + 2.0 * u * t * c.y + t * t * b.y,
                        );
                        edge(prev, p);
                        prev = p;
                    }
                }
                Segment::Cubic(a, c0, c1, b) => {
                    let mut prev = a;
                    for i in 1..=64 {
                        let t = i as f32 / 64.0;
                        let u = 1.0 - t;
                        let p = point(
                            u * u * u * a.x
                                + 3.0 * u * u * t * c0.x
                                + 3.0 * u * t * t * c1.x
                                + t * t * t * b.x,
                            u * u * u * a.y
                                + 3.0 * u * u * t * c0.y
                                + 3.0 * u * t * t * c1.y
                                + t * t * t * b.y,
                        );
                        edge(prev, p);
                        prev = p;
                    }
                }
            }
        }
        ((area * 0.5).abs(), length)
    }

    #[test]
    fn coverage_matches_the_outline_area() {
        // Glyphs without overlapping contours: coverage sums to the exact outline area.
        for (text, weight) in [("I", 400.0), ("O", 700.0), ("o", 300.0)] {
            let face = Face::new(INTER, weight, 20.0);
            let id = face.shape(text, false, 0.0, false)[0].id;
            for size_px in [12.0f32, 37.5, 300.0] {
                let mut pen = PathPen::new(size_px / face.units_per_em, 10.3, size_px + 5.6);
                assert!(face.draw(id, &mut pen));
                let rect = pen.pixel_rect();
                let mut plane = vec![0.0; (rect.width() * rect.height()) as usize];
                let mut raster = Rasterizer::new(0, 0);
                rasterize(&mut raster, &pen.segments, rect, rect, &mut plane);
                assert!(plane.iter().all(|&c| (0.0..=1.0).contains(&c)));
                let covered: f64 = plane.iter().map(|&c| f64::from(c)).sum();
                let (area, length) = outline_area(&pen.segments);
                // Flattening curves to FLATNESS loses at most 2/3 FLATNESS px² per px of
                // outline; the rest is exact.
                let bound = 0.7 * f64::from(FLATNESS) * length;
                assert!(
                    (covered - area).abs() < bound,
                    "{text} at {size_px}px: {covered} vs {area} (bound {bound})"
                );
                if size_px >= 300.0 {
                    assert!(plane.contains(&1.0), "large glyphs have solid interiors");
                }
            }
        }
    }

    #[test]
    fn text_edges_are_gamma_corrected() {
        // White text over an unknown picture: an edge with coverage c gets the alpha whose
        // display-space blend over black emits c of the light.
        let white = 1.0;
        for c in [0.1f32, 0.25, 0.5, 0.9] {
            let a = adjust(c, white, 1.0, 0.0, 0.0);
            assert!((a - c.powf(1.0 / 2.4)).abs() < 1e-5, "{c}: {a}");
            assert!((decode(a) - c).abs() < 1e-5);
        }
        // Black text: judged against white, its edges get lighter alphas.
        for c in [0.1f32, 0.5, 0.9] {
            let a = adjust(c, 0.0, 0.0, 1.0, 1.0);
            let shown = (1.0 - a) * 1.0; // display value over white
            assert!((decode(shown) - (1.0 - c)).abs() < 1e-5);
            assert!(a < c);
        }
        // Solid pixels and empty pixels are untouched.
        assert_eq!(adjust(0.0, 1.0, 1.0, 0.0, 0.0), 0.0);
        assert_eq!(adjust(1.0, 1.0, 1.0, 0.0, 0.0), 1.0);
    }

    #[test]
    fn edge_alpha_makes_display_blends_emit_linear_light() {
        // For any text and background shade, blending display values with the adjusted
        // alpha emits the light of blending linear light with the coverage.
        let shades = (0..=16).map(|i| i as f32 / 16.0);
        for fg in shades.clone() {
            for bg in shades.clone() {
                if (fg - bg).abs() < 1.0 / 64.0 {
                    continue;
                }
                for i in 1..20 {
                    let c = i as f32 / 20.0;
                    let a = adjust(c, fg, decode(fg), bg, decode(bg));
                    let shown = a * fg + (1.0 - a) * bg;
                    let want = c * decode(fg) + (1.0 - c) * decode(bg);
                    assert!(
                        (decode(shown) - want).abs() < 2e-6,
                        "fg {fg} bg {bg} c {c}: {} vs {want}",
                        decode(shown)
                    );
                }
            }
        }
    }

    #[test]
    fn text_edges_over_an_opaque_box_blend_in_linear_light() {
        // The same glyphs with and without an opaque box: over the box the background is
        // known, so the displayed edge must carry exactly the coverage's share of light.
        let mut boxed = TitleSpec::new(Template::LowerThird, ["Amina Haddad"]);
        let box_color = Color::rgb(40, 40, 40);
        boxed.backing = Some(Backing {
            color: box_color,
            opacity: 1.0,
            corner_radius: 0.0,
            ..Backing::default()
        });
        let l = layout(&boxed, 1920, 1080);
        let mut bare = boxed.clone();
        bare.backing = None;
        let with = render_layout(&boxed, &l, 1920, 1080, PixelFormat::Rgba16);
        let without = render_layout(&bare, &l, 1920, 1080, PixelFormat::Rgba16);
        let box_linear = decode(box_color.to_f32()[0]);
        let mut edges = 0;
        for y in with.y..with.y + with.height {
            for x in with.x..with.x + with.width {
                let [_, _, _, a] = without.pixel(x, y);
                if a <= 0.0 || a >= 1.0 {
                    continue;
                }
                // White text judged against black: the alpha is the encoded coverage.
                let c = decode(a);
                let shown = with.pixel(x, y);
                assert_eq!(shown[3], 1.0);
                let want = c + (1.0 - c) * box_linear;
                assert!(
                    (decode(shown[0]) - want).abs() < 2e-4,
                    "({x}, {y}) c {c}: {} vs {want}",
                    decode(shown[0])
                );
                edges += 1;
            }
        }
        assert!(edges > 200, "{edges}");
    }

    #[test]
    fn colored_layers_stay_premultiplied() {
        let mut spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide"]);
        spec.lines[0].color = Some(Color::rgb(255, 40, 10));
        spec.lines[1].color = Some(Color::rgb(10, 200, 255));
        spec.shadow = Some(Shadow {
            color: Color::rgb(0, 0, 90),
            opacity: 0.8,
            ..Shadow::default()
        });
        for format in [PixelFormat::Rgba8, PixelFormat::Rgba16] {
            let img = render(&spec, 1280, 720, format);
            for y in img.y..img.y + img.height {
                for x in img.x..img.x + img.width {
                    let [r, g, b, a] = img.pixel(x, y);
                    assert!(r <= a && g <= a && b <= a, "{format:?} ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn arabic_and_tifinagh_draw_from_their_fallback_fonts() {
        for (text, family) in [
            ("الصويرة", "Noto Sans Arabic"),
            ("ⵜⴰⵎⴰⵣⵉⵖⵜ", "Noto Sans Tifinagh"),
        ] {
            let spec = white_on_nothing(text, 0.1);
            let font = bundled_fonts().iter().position(|f| f.family == family);
            let l = layout(&spec, 1920, 1080);
            assert!(!l.lines[0].glyphs.is_empty());
            for g in &l.lines[0].glyphs {
                assert_eq!((Some(g.font), g.id == 0), (font, false), "{text}");
            }
            let image = render(&spec, 1920, 1080, PixelFormat::Rgba8);
            assert!(image.visible_bounds().is_some());
        }
    }

    #[test]
    fn missing_glyphs_draw_boxes() {
        // No bundled font has CJK or emoji: they show as boxes rather than vanish, so the
        // editor can see something is there.
        for text in ["東京", "👍🏽"] {
            let spec = white_on_nothing(text, 0.1);
            assert!(
                render(&spec, 1920, 1080, PixelFormat::Rgba8)
                    .visible_bounds()
                    .is_some()
            );
        }
    }

    #[test]
    fn hostile_values_and_frames_do_not_panic() {
        let mut spec = TitleSpec::new(Template::LowerThird, ["Big\u{0}", "", "x"]);
        spec.lines[0].size = Some(f32::INFINITY);
        spec.backing = Some(Backing {
            padding_x: f32::NAN,
            padding_y: -1.0,
            corner_radius: 1e30,
            opacity: f32::NAN,
            ..Backing::default()
        });
        spec.shadow = Some(Shadow {
            offset_x: -1e30,
            offset_y: f32::NAN,
            blur: 1e30,
            opacity: 1e30,
            ..Shadow::default()
        });
        let sides = [0, 1, 7, 1080, MAX_FRAME_SIDE, MAX_FRAME_SIDE + 1, u32::MAX];
        for &w in &sides {
            for &h in &[0, 1, 9, 720, MAX_FRAME_SIDE + 1, u32::MAX] {
                if (w as u64) * (h as u64) > 1 << 26 {
                    // Big enough frames: layout only (the cap below keeps memory bounded).
                    let _ = layout(&spec, w, h);
                    continue;
                }
                let img = render(&spec, w, h, PixelFormat::Rgba8);
                assert!(img.x + img.width <= w && img.y + img.height <= h);
            }
        }
        assert!(render(&spec, MAX_FRAME_SIDE + 1, 1080, PixelFormat::Rgba8).is_empty());
        assert!(render(&spec, u32::MAX, 2, PixelFormat::Rgba8).is_empty());
    }

    #[test]
    fn rendered_pixels_are_premultiplied_and_solid_inside() {
        let spec = white_on_nothing("HI", 0.2);
        let img = render(&spec, 1920, 1080, PixelFormat::Rgba16);
        let Pixels::Rgba16(p) = &img.pixels else {
            panic!()
        };
        let mut solid = 0;
        let mut edges = 0;
        for px in p.as_chunks::<4>().0 {
            assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
            match px[3] {
                0 => assert_eq!(*px, [0; 4]),
                65535 => {
                    assert_eq!(*px, [65535; 4]);
                    solid += 1;
                }
                _ => edges += 1,
            }
        }
        assert!(solid > 5000 && edges > 100, "solid {solid} edges {edges}");
    }

    #[test]
    fn eight_and_sixteen_bit_agree() {
        let spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad", "Guide"]);
        let a = render(&spec, 1280, 720, PixelFormat::Rgba8);
        let b = render(&spec, 1280, 720, PixelFormat::Rgba16);
        assert_eq!((a.x, a.y, a.width, a.height), (b.x, b.y, b.width, b.height));
        let (Pixels::Rgba8(p8), Pixels::Rgba16(p16)) = (&a.pixels, &b.pixels) else {
            panic!()
        };
        for (x, y) in p8.iter().zip(p16) {
            let diff = (f32::from(*x) / 255.0 - f32::from(*y) / 65535.0).abs();
            assert!(diff <= 0.5 / 255.0 + 1e-6);
        }
    }

    #[test]
    fn rendering_is_deterministic_and_resolution_independent() {
        let spec = TitleSpec::new(Template::PlaceAndDate, ["Essaouira", "June 2026"]);
        let a = render(&spec, 1920, 1080, PixelFormat::Rgba8);
        let b = render(&spec, 1920, 1080, PixelFormat::Rgba8);
        assert_eq!(a, b);
        // The same title at 4K covers the same part of the frame.
        let k = render(&spec, 3840, 2160, PixelFormat::Rgba8);
        let [ax0, ay0, ax1, ay1] = a.visible_bounds().unwrap();
        let [kx0, ky0, kx1, ky1] = k.visible_bounds().unwrap();
        for (lo, hi) in [(ax0, kx0), (ay0, ky0), (ax1, kx1), (ay1, ky1)] {
            assert!((lo as i64 * 2 - hi as i64).abs() <= 3, "{lo} vs {hi}");
        }
    }

    #[test]
    fn backing_is_opaque_inside_with_soft_corners() {
        let mut spec = TitleSpec::new(Template::LowerThird, ["Amina Haddad"]);
        spec.backing = Some(Backing {
            color: Color::rgb(20, 20, 20),
            opacity: 1.0,
            corner_radius: 0.01,
            ..Backing::default()
        });
        let l = layout(&spec, 1920, 1080);
        let img = render_layout(&spec, &l, 1920, 1080, PixelFormat::Rgba8);
        let b = l.backing.unwrap().to_pixels(1080);
        // Inside the box, away from text: the box color, fully opaque.
        let inside = img.pixel(b.x0 as u32 + 3, (0.5 * (b.y0 + b.y1)) as u32);
        assert_eq!(inside, [20.0 / 255.0, 20.0 / 255.0, 20.0 / 255.0, 1.0]);
        // The rounded corner is transparent at the very corner, partial along the arc.
        assert_eq!(img.pixel(b.x0.round() as u32, b.y0.round() as u32)[3], 0.0);
        // Outside the box: nothing.
        assert_eq!(img.pixel(b.x0 as u32 - 2, b.y0 as u32 + 20)[3], 0.0);
    }

    #[test]
    fn shadows_are_soft_and_offset() {
        let mut spec = white_on_nothing("I", 0.3);
        spec.shadow = Some(Shadow {
            offset_x: 0.01,
            offset_y: 0.0,
            blur: 0.004,
            opacity: 1.0,
            ..Shadow::default()
        });
        let with = render(&spec, 1920, 1080, PixelFormat::Rgba8);
        spec.shadow = None;
        let without = render(&spec, 1920, 1080, PixelFormat::Rgba8);
        let [x0, y0, x1, y1] = without.visible_bounds().unwrap();
        let [sx0, _, sx1, _] = with.visible_bounds().unwrap();
        assert!(sx1 > x1 + 10, "shadow extends right: {sx1} vs {x1}");
        assert!(sx0 + 15 >= x0, "and barely left: {sx0} vs {x0}");
        // Right of the stem, the shadow is dark and partially transparent.
        let mid_y = (y0 + y1) / 2;
        let p = with.pixel(x1 + 4, mid_y);
        assert!(p[3] > 0.1 && p[3] < 1.0 && p[0] == 0.0, "{p:?}");
    }

    #[test]
    fn empty_and_offscreen_titles_render_nothing() {
        let spec = TitleSpec::new(Template::CenteredTitle, [""]);
        assert!(render(&spec, 1920, 1080, PixelFormat::Rgba8).is_empty());
        let mut spec = white_on_nothing("x", 0.1);
        spec.safe_area = SafeArea::uniform(0.0);
        assert!(render(&spec, 0, 0, PixelFormat::Rgba8).is_empty());
    }

    #[test]
    fn blur_radii_match_sigma() {
        for sigma in [1.0f32, 2.5, 8.0, 30.0] {
            let radii = box_blur_radii(sigma);
            // Variance of a box of radius r is ((2r+1)^2 - 1) / 12.
            let variance: f32 = radii
                .iter()
                .map(|&r| (((2 * r + 1) * (2 * r + 1)) as f32 - 1.0) / 12.0)
                .sum();
            assert!((variance.sqrt() - sigma).abs() < 0.6, "{sigma}: {radii:?}");
        }
        assert_eq!(box_blur_radii(0.2), [0, 0, 0]);
    }
}
