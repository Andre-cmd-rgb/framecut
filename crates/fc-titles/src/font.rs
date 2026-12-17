//! The bundled font: Inter, as one variable font with weight and optical-size axes.
//!
//! Titles never use system fonts, so the same title lays out and rasterizes identically on
//! every platform.

use std::sync::OnceLock;

use harfrust::{Direction, Feature, FontRef, ShaperData, ShaperInstance, Tag, UnicodeBuffer};
use skrifa::MetadataProvider;
use skrifa::instance::{Location, Size};
use skrifa::outline::{DrawSettings, OutlineGlyphCollection, OutlinePen};

static INTER: &[u8] = include_bytes!("../fonts/InterVariable.ttf");

/// The bundled font family.
pub const FONT_FAMILY: &str = "Inter";
/// The bundled font's release.
pub const FONT_VERSION: &str = "4.1";
/// The bundled font's license (SIL Open Font License 1.1), to show with other notices.
pub const FONT_LICENSE: &str = include_str!("../fonts/LICENSE.txt");

/// Shaping positions are in 1/64 font unit.
const SUBUNITS: i32 = 64;

pub(crate) fn font() -> FontRef<'static> {
    FontRef::new(INTER).expect("the bundled font parses")
}

fn shaper_data() -> &'static ShaperData {
    static DATA: OnceLock<ShaperData> = OnceLock::new();
    DATA.get_or_init(|| ShaperData::new(&font()))
}

/// Axis ranges read from the font once.
struct Axes {
    weight: (f32, f32),
    optical_size: (f32, f32),
}

fn axes() -> &'static Axes {
    static AXES: OnceLock<Axes> = OnceLock::new();
    AXES.get_or_init(|| {
        let font = font();
        let range = |tag: &[u8; 4], fallback: (f32, f32)| {
            font.axes()
                .iter()
                .find(|axis| axis.tag() == Tag::new(tag))
                .map(|axis| (axis.min_value(), axis.max_value()))
                .unwrap_or(fallback)
        };
        Axes {
            weight: range(b"wght", (400.0, 400.0)),
            optical_size: range(b"opsz", (14.0, 14.0)),
        }
    })
}

/// The optical size for text `size` frame heights tall: Inter's display design for titles,
/// its text design for small captions. Chosen from the size relative to the frame (as if the
/// frame were 1080 lines), so a title looks the same at every output resolution.
pub(crate) fn optical_size_for(size: f32) -> f32 {
    let (lo, hi) = axes().optical_size;
    (size * 1080.0 * 0.75).clamp(lo, hi)
}

pub(crate) fn clamp_weight(weight: f32) -> f32 {
    let (lo, hi) = axes().weight;
    weight.clamp(lo, hi)
}

/// One instance of the variable font. Metrics are in em.
pub(crate) struct Face {
    pub weight: f32,
    pub optical_size: f32,
    location: Location,
    shaper_instance: ShaperInstance,
    outlines: OutlineGlyphCollection<'static>,
    pub units_per_em: f32,
    pub descent: f32,
    pub cap_height: f32,
}

impl std::fmt::Debug for Face {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Face")
            .field("weight", &self.weight)
            .field("optical_size", &self.optical_size)
            .finish_non_exhaustive()
    }
}

/// A glyph from shaping, positioned in em relative to the start of the run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ShapedGlyph {
    pub id: u32,
    /// Byte offset of the glyph's cluster in the shaped text.
    pub cluster: u32,
    /// Pen position before this glyph, including tracking.
    pub x: f32,
    pub x_offset: f32,
    pub y_offset: f32,
    /// Advance including tracking.
    pub advance: f32,
}

impl Face {
    pub fn new(weight: f32, optical_size: f32) -> Face {
        let font = font();
        let weight = clamp_weight(weight);
        let optical_size = {
            let (lo, hi) = axes().optical_size;
            optical_size.clamp(lo, hi)
        };
        let location = font
            .axes()
            .location([("wght", weight), ("opsz", optical_size)]);
        let shaper_instance = ShaperInstance::from_coords(&font, location.coords().iter().copied());
        let metrics = font.metrics(Size::unscaled(), &location);
        let upem = f32::from(metrics.units_per_em);
        Face {
            weight,
            optical_size,
            shaper_instance,
            units_per_em: upem,
            descent: -metrics.descent / upem,
            cap_height: metrics.cap_height.unwrap_or(metrics.ascent * 0.7) / upem,
            location,
            outlines: font.outline_glyphs(),
        }
    }

    /// Shapes one run of `text` in one direction with kerning, ligatures and contextual
    /// forms. Glyphs come out in visual order (left to right), right-to-left runs too.
    ///
    /// `tracking` (em) is added after every cluster, so combining marks stay on their
    /// letter; tracked text also turns off ligatures, which would swallow the spacing.
    /// `uppercase` turns on case-sensitive punctuation.
    pub fn shape(&self, text: &str, rtl: bool, tracking: f32, uppercase: bool) -> Vec<ShapedGlyph> {
        if text.is_empty() {
            return Vec::new();
        }
        let font = font();
        let shaper = shaper_data()
            .shaper(&font)
            .instance(Some(&self.shaper_instance))
            .build();
        let mut buffer = UnicodeBuffer::new();
        buffer.push_str(text);
        buffer.set_direction(if rtl {
            Direction::RightToLeft
        } else {
            Direction::LeftToRight
        });
        buffer.guess_segment_properties();
        let mut features = Vec::new();
        if uppercase {
            features.push(Feature::new(Tag::new(b"case"), 1, ..));
        }
        if tracking != 0.0 {
            features.push(Feature::new(Tag::new(b"liga"), 0, ..));
            features.push(Feature::new(Tag::new(b"clig"), 0, ..));
        }
        let scale = self.units_per_em as i32 * SUBUNITS;
        let output = shaper.shape(
            buffer,
            harfrust::ShapeOptions::new()
                .scale(Some(scale))
                .features(&features),
        );
        let per_em = 1.0 / scale as f32;
        let infos = output.glyph_infos();
        let mut x = 0.0f32;
        let mut glyphs = Vec::with_capacity(infos.len());
        for (i, (info, pos)) in infos.iter().zip(output.glyph_positions()).enumerate() {
            let cluster_ends = infos
                .get(i + 1)
                .is_none_or(|next| next.cluster != info.cluster);
            let tracked = if cluster_ends { tracking } else { 0.0 };
            let advance = pos.x_advance as f32 * per_em + tracked;
            glyphs.push(ShapedGlyph {
                id: info.glyph_id,
                cluster: info.cluster,
                x,
                x_offset: pos.x_offset as f32 * per_em,
                y_offset: pos.y_offset as f32 * per_em,
                advance,
            });
            x += advance;
        }
        glyphs
    }

    /// Draws glyph `id` into `pen` in font units (y up), with this instance's variations.
    /// Returns false for glyphs without an outline (spaces).
    pub fn draw(&self, id: u32, pen: &mut impl OutlinePen) -> bool {
        let Some(glyph) = self.outlines.get(skrifa::GlyphId::new(id)) else {
            return false;
        };
        glyph
            .draw(
                DrawSettings::unhinted(Size::unscaled(), &self.location),
                pen,
            )
            .is_ok()
    }
}

/// Collects the control-point bounds of an outline (a superset of the ink).
#[derive(Debug, Clone, Copy)]
pub(crate) struct BoundsPen {
    pub min: [f32; 2],
    pub max: [f32; 2],
}

impl BoundsPen {
    pub fn new() -> BoundsPen {
        BoundsPen {
            min: [f32::INFINITY; 2],
            max: [f32::NEG_INFINITY; 2],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.min[0] > self.max[0]
    }

    fn add(&mut self, x: f32, y: f32) {
        self.min = [self.min[0].min(x), self.min[1].min(y)];
        self.max = [self.max[0].max(x), self.max[1].max(y)];
    }
}

impl OutlinePen for BoundsPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.add(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.add(x, y);
    }
    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.add(cx0, cy0);
        self.add(x, y);
    }
    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.add(cx0, cy0);
        self.add(cx1, cy1);
        self.add(x, y);
    }
    fn close(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn width(face: &Face, text: &str) -> f32 {
        face.shape(text, false, 0.0, false)
            .iter()
            .map(|g| g.advance)
            .sum()
    }

    #[test]
    fn font_has_the_axes_titles_use() {
        assert_eq!(axes().weight, (100.0, 900.0));
        assert_eq!(axes().optical_size, (14.0, 32.0));
        assert!(FONT_LICENSE.contains("SIL OPEN FONT LICENSE Version 1.1"));
    }

    #[test]
    fn metrics_are_sane() {
        let face = Face::new(400.0, 14.0);
        assert_eq!(face.units_per_em, 2048.0);
        assert!(
            face.cap_height > 0.65 && face.cap_height < 0.8,
            "{}",
            face.cap_height
        );
        assert!(
            face.descent > 0.15 && face.descent < 0.35,
            "{}",
            face.descent
        );
    }

    #[test]
    fn kerning_is_applied() {
        let face = Face::new(600.0, 32.0);
        let pair = width(&face, "AV");
        let apart = width(&face, "A") + width(&face, "V");
        assert!(pair < apart - 0.02, "AV {pair} vs A+V {apart}");
        let to = width(&face, "To");
        assert!(to < width(&face, "T") + width(&face, "o") - 0.02);
    }

    #[test]
    fn weight_and_optical_size_change_shapes() {
        let text = "Essaouira";
        let regular = width(&Face::new(400.0, 32.0), text);
        let bold = width(&Face::new(700.0, 32.0), text);
        assert!(bold > regular * 1.03, "bold {bold} regular {regular}");
        // The display design is set tighter than the text design.
        let text_design = width(&Face::new(400.0, 14.0), text);
        assert!(
            text_design > regular,
            "text {text_design} display {regular}"
        );
        // Out-of-range weights clamp to the axis.
        assert_eq!(Face::new(1200.0, 20.0).weight, 900.0);
    }

    #[test]
    fn tracking_is_added_after_each_glyph() {
        let face = Face::new(400.0, 20.0);
        let plain = face.shape("MAROC", false, 0.0, true);
        let tracked = face.shape("MAROC", false, 0.1, true);
        assert_eq!(plain.len(), tracked.len());
        let sum = |g: &[ShapedGlyph]| g.iter().map(|g| g.advance).sum::<f32>();
        assert!((sum(&tracked) - sum(&plain) - 0.5).abs() < 1e-4);
        assert!((tracked[4].x - plain[4].x - 0.4).abs() < 1e-4);
    }

    #[test]
    fn tracking_keeps_combining_marks_on_their_letter() {
        // No precomposed q with an acute accent: the mark stays a separate glyph.
        let face = Face::new(400.0, 20.0);
        let plain = face.shape("q\u{301}x", false, 0.0, false);
        let tracked = face.shape("q\u{301}x", false, 0.3, false);
        assert_eq!(plain.len(), 3);
        assert_eq!(tracked.len(), 3);
        // The mark sits where it does without tracking; the spacing comes after it.
        let mark = |g: &[ShapedGlyph]| g[1].x + g[1].x_offset - g[0].x;
        assert!((mark(&tracked) - mark(&plain)).abs() < 1e-6);
        assert!((tracked[2].x - plain[2].x - 0.3).abs() < 1e-5);
    }

    #[test]
    fn right_to_left_runs_come_out_in_visual_order() {
        let face = Face::new(400.0, 20.0);
        // Hebrew letters are missing from the font, but the run is still reversed: the
        // first character's cluster ends up on the right.
        let glyphs = face.shape("אבג", true, 0.0, false);
        let clusters: Vec<u32> = glyphs.iter().map(|g| g.cluster).collect();
        assert_eq!(clusters, [4, 2, 0]);
        // Latin shaped left to right stays in reading order.
        let glyphs = face.shape("abc", false, 0.0, false);
        let clusters: Vec<u32> = glyphs.iter().map(|g| g.cluster).collect();
        assert_eq!(clusters, [0, 1, 2]);
    }

    #[test]
    fn outlines_follow_the_weight() {
        let ink = |weight: f32| {
            let face = Face::new(weight, 20.0);
            let id = face.shape("l", false, 0.0, false)[0].id;
            let mut pen = BoundsPen::new();
            assert!(face.draw(id, &mut pen));
            pen.max[0] - pen.min[0]
        };
        assert!(ink(900.0) > ink(100.0) * 2.0);
        let face = Face::new(400.0, 20.0);
        let space = face.shape(" ", false, 0.0, false)[0].id;
        let mut pen = BoundsPen::new();
        face.draw(space, &mut pen);
        assert!(pen.is_empty());
    }
}
