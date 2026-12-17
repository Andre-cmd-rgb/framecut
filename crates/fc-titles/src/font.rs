//! The bundled fonts: Inter, as one variable font with weight and optical-size axes, and
//! fallbacks for the scripts Inter lacks, chosen per run by Unicode script.
//!
//! Titles never use system fonts, so the same title lays out and rasterizes identically on
//! every platform.

use std::sync::OnceLock;

use harfrust::{Direction, Feature, FontRef, ShaperData, ShaperInstance, Tag, UnicodeBuffer};
use skrifa::MetadataProvider;
use skrifa::charmap::Charmap;
use skrifa::instance::{Location, Size};
use skrifa::outline::{DrawSettings, OutlineGlyphCollection, OutlinePen};
use unicode_script::{Script, UnicodeScript};

/// The main bundled font family.
pub const FONT_FAMILY: &str = "Inter";
/// The main bundled font's release.
pub const FONT_VERSION: &str = "4.1";
/// The main bundled font's license (SIL Open Font License 1.1), to show with other notices.
/// The fallbacks' licenses are in [`bundled_fonts`].
pub const FONT_LICENSE: &str = include_str!("../fonts/LICENSE.txt");

/// A font compiled into Framecut. See `fonts/README.md` for where each comes from.
#[derive(Debug)]
#[non_exhaustive]
pub struct BundledFont {
    pub family: &'static str,
    pub version: &'static str,
    /// The file in `crates/fc-titles/fonts`.
    pub file: &'static str,
    /// Its license (SIL Open Font License 1.1), to show and ship with Framecut's notices.
    pub license: &'static str,
    data: &'static [u8],
    /// Scripts it sets where Inter has no glyph. Empty for Inter, which sets everything else.
    scripts: &'static [Script],
    /// Its letters join (a cursive script): spacing them out (tracking) would break the joins,
    /// so tracked styles set it untracked.
    joined: bool,
}

impl BundledFont {
    /// What it adds to the binary, in bytes.
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }
}

/// Index of a font in [`bundled_fonts`].
pub(crate) type FontId = usize;

/// Inter, the font every title is set in.
pub(crate) const INTER: FontId = 0;

const FONT_COUNT: usize = 3;

/// Inter first, then the fallbacks in the order they are tried. To add one (a CJK font
/// loaded on demand, say), put its file and license in `fonts/` with their source in
/// `fonts/README.md`, add a row here with its scripts, ship the license in
/// `scripts/package.ps1`, and update `FONT_COUNT` and the size test below.
static FONTS: [BundledFont; FONT_COUNT] = [
    BundledFont {
        family: FONT_FAMILY,
        version: FONT_VERSION,
        file: "InterVariable.ttf",
        license: FONT_LICENSE,
        data: include_bytes!("../fonts/InterVariable.ttf"),
        scripts: &[],
        joined: false,
    },
    BundledFont {
        family: "Noto Sans Arabic",
        version: "2.013",
        file: "NotoSansArabic-Regular.ttf",
        license: include_str!("../fonts/NotoSansArabic-LICENSE.txt"),
        data: include_bytes!("../fonts/NotoSansArabic-Regular.ttf"),
        scripts: &[Script::Arabic],
        joined: true,
    },
    BundledFont {
        family: "Noto Sans Tifinagh",
        version: "2.006",
        file: "NotoSansTifinagh-Regular.ttf",
        license: include_str!("../fonts/NotoSansTifinagh-LICENSE.txt"),
        data: include_bytes!("../fonts/NotoSansTifinagh-Regular.ttf"),
        scripts: &[Script::Tifinagh],
        joined: false,
    },
];

/// Every font compiled into Framecut, Inter first, with its license for an about screen.
pub fn bundled_fonts() -> &'static [BundledFont] {
    &FONTS
}

/// Shaping positions are in 1/64 font unit.
const SUBUNITS: i32 = 64;

pub(crate) fn font(id: FontId) -> FontRef<'static> {
    FontRef::new(FONTS[id].data).expect("the bundled fonts parse")
}

fn shaper_data(id: FontId) -> &'static ShaperData {
    static DATA: [OnceLock<ShaperData>; FONT_COUNT] = [const { OnceLock::new() }; FONT_COUNT];
    DATA[id].get_or_init(|| ShaperData::new(&font(id)))
}

fn charmap(id: FontId) -> &'static Charmap<'static> {
    static MAPS: [OnceLock<Charmap<'static>>; FONT_COUNT] = [const { OnceLock::new() }; FONT_COUNT];
    MAPS[id].get_or_init(|| font(id).charmap())
}

/// Whether font `id` has a glyph for `c`.
pub(crate) fn covers(id: FontId, c: char) -> bool {
    charmap(id).map(c).is_some_and(|g| g.to_u32() != 0)
}

/// The font for a character that does not continue the run before it: Inter if it has the
/// glyph, else the fallback for the character's script (for a character shared by scripts,
/// such as the Arabic comma, one of the scripts that use it), else any fallback with the
/// glyph. With none, Inter, which draws its missing-glyph box.
pub(crate) fn font_for(c: char) -> FontId {
    if covers(INTER, c) {
        return INTER;
    }
    let script = c.script();
    let extensions = c.script_extension();
    let used_by = |f: &BundledFont| {
        f.scripts.iter().any(|&s| {
            s == script
                || (matches!(script, Script::Common | Script::Inherited)
                    && extensions.contains_script(s))
        })
    };
    let fallbacks = || (1..FONT_COUNT).filter(|&id| covers(id, c));
    fallbacks()
        .find(|&id| used_by(&FONTS[id]))
        .or_else(|| fallbacks().next())
        .unwrap_or(INTER)
}

/// Whether `c` stays in the font of the character before it (at the same bidi level): marks,
/// joiners and other invisible format characters always do, so a letter keeps its accents
/// and an Arabic word its joins; spaces and punctuation shared by scripts do when that font
/// has them, so they don't break up a run.
pub(crate) fn continues(c: char, previous: FontId) -> bool {
    let script = c.script();
    script == Script::Inherited
        || matches!(
            c,
            '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{fe00}'..='\u{fe0f}'
                | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0020}'..='\u{e007f}'
        )
        || (script == Script::Common && covers(previous, c))
}

/// Axis ranges read from a font once.
struct Axes {
    weight: (f32, f32),
    optical_size: (f32, f32),
}

fn axes(id: FontId) -> &'static Axes {
    static AXES: [OnceLock<Axes>; FONT_COUNT] = [const { OnceLock::new() }; FONT_COUNT];
    AXES[id].get_or_init(|| {
        let font = font(id);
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
    let (lo, hi) = axes(INTER).optical_size;
    (size * 1080.0 * 0.75).clamp(lo, hi)
}

/// `weight` within Inter's weight axis.
pub(crate) fn clamp_weight(weight: f32) -> f32 {
    let (lo, hi) = axes(INTER).weight;
    weight.clamp(lo, hi)
}

/// The weight and optical size font `id` can show for the requested ones: clamped to its
/// axes, or its own for a font without them.
pub(crate) fn instance_of(id: FontId, weight: f32, optical_size: f32) -> (f32, f32) {
    let axes = axes(id);
    (
        weight.clamp(axes.weight.0, axes.weight.1),
        optical_size.clamp(axes.optical_size.0, axes.optical_size.1),
    )
}

/// One instance of a bundled font (Inter at a weight and optical size, or a fallback).
/// Metrics are in em.
pub(crate) struct Face {
    pub font: FontId,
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
            .field("font", &FONTS[self.font].family)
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
    /// Font `id` at `weight` and `optical_size`, held to what the font has
    /// ([`instance_of`]).
    pub fn new(id: FontId, weight: f32, optical_size: f32) -> Face {
        let font = font(id);
        let (weight, optical_size) = instance_of(id, weight, optical_size);
        let location = font
            .axes()
            .location([("wght", weight), ("opsz", optical_size)]);
        let shaper_instance = ShaperInstance::from_coords(&font, location.coords().iter().copied());
        let metrics = font.metrics(Size::unscaled(), &location);
        let upem = f32::from(metrics.units_per_em);
        Face {
            font: id,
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

    /// The tracking this face applies for a style's `tracking`: none for a joined script.
    pub fn tracking(&self, tracking: f32) -> f32 {
        if FONTS[self.font].joined {
            0.0
        } else {
            tracking
        }
    }

    /// Shapes one run of `text` in one direction with kerning, ligatures and contextual
    /// forms. Glyphs come out in visual order (left to right), right-to-left runs too.
    ///
    /// `tracking` (em) is added after every cluster, so combining marks stay on their
    /// letter; tracked text also turns off ligatures, which would swallow the spacing. A
    /// joined script is never tracked ([`Face::tracking`]). `uppercase` turns on
    /// case-sensitive punctuation.
    pub fn shape(&self, text: &str, rtl: bool, tracking: f32, uppercase: bool) -> Vec<ShapedGlyph> {
        if text.is_empty() {
            return Vec::new();
        }
        let tracking = self.tracking(tracking);
        let font = font(self.font);
        let shaper = shaper_data(self.font)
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
        assert_eq!(axes(INTER).weight, (100.0, 900.0));
        assert_eq!(axes(INTER).optical_size, (14.0, 32.0));
        assert!(FONT_LICENSE.contains("SIL OPEN FONT LICENSE Version 1.1"));
    }

    #[test]
    fn metrics_are_sane() {
        let face = Face::new(INTER, 400.0, 14.0);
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
        let face = Face::new(INTER, 600.0, 32.0);
        let pair = width(&face, "AV");
        let apart = width(&face, "A") + width(&face, "V");
        assert!(pair < apart - 0.02, "AV {pair} vs A+V {apart}");
        let to = width(&face, "To");
        assert!(to < width(&face, "T") + width(&face, "o") - 0.02);
    }

    #[test]
    fn weight_and_optical_size_change_shapes() {
        let text = "Essaouira";
        let regular = width(&Face::new(INTER, 400.0, 32.0), text);
        let bold = width(&Face::new(INTER, 700.0, 32.0), text);
        assert!(bold > regular * 1.03, "bold {bold} regular {regular}");
        // The display design is set tighter than the text design.
        let text_design = width(&Face::new(INTER, 400.0, 14.0), text);
        assert!(
            text_design > regular,
            "text {text_design} display {regular}"
        );
        // Out-of-range weights clamp to the axis.
        assert_eq!(Face::new(INTER, 1200.0, 20.0).weight, 900.0);
    }

    #[test]
    fn tracking_is_added_after_each_glyph() {
        let face = Face::new(INTER, 400.0, 20.0);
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
        let face = Face::new(INTER, 400.0, 20.0);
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
        let face = Face::new(INTER, 400.0, 20.0);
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

    fn id(family: &str) -> FontId {
        FONTS.iter().position(|f| f.family == family).unwrap()
    }

    /// The fonts and what each adds to the binary. A new or updated font changes these
    /// numbers on purpose; fonts/README.md lists the same sizes.
    #[test]
    fn bundled_fonts_and_their_size() {
        let fonts: Vec<(&str, &str, usize)> = bundled_fonts()
            .iter()
            .map(|f| (f.family, f.version, f.byte_len()))
            .collect();
        assert_eq!(
            fonts,
            [
                ("Inter", "4.1", 879_708),
                ("Noto Sans Arabic", "2.013", 142_140),
                ("Noto Sans Tifinagh", "2.006", 59_124),
            ]
        );
        let fallbacks: usize = bundled_fonts()[1..].iter().map(BundledFont::byte_len).sum();
        assert_eq!(fallbacks, 201_264);
        for font in bundled_fonts() {
            assert!(font.license.contains("SIL OPEN FONT LICENSE Version 1.1"));
            let parsed = self::font(id(font.family));
            assert!(parsed.charmap().mappings().count() > 50, "{}", font.family);
        }
        assert!(bundled_fonts()[1].license.contains("notofonts/arabic"));
        assert!(bundled_fonts()[2].license.contains("notofonts/tifinagh"));
    }

    #[test]
    fn characters_pick_a_font_by_script() {
        let (arabic, tifinagh) = (id("Noto Sans Arabic"), id("Noto Sans Tifinagh"));
        assert_eq!(font_for('a'), INTER);
        assert_eq!(font_for('Ж'), INTER);
        assert_eq!(font_for('ص'), arabic);
        assert_eq!(font_for('\u{FEFB}'), arabic, "a presentation form");
        assert_eq!(font_for('ⵜ'), tifinagh);
        // Shared by several scripts: the Arabic comma and digits go to the Arabic font.
        assert_eq!(font_for('\u{60C}'), arabic);
        assert_eq!(font_for('\u{663}'), arabic);
        // Nothing bundled has these: Inter's missing-glyph box.
        for c in ['東', '👍', '\u{10FFFF}'] {
            assert_eq!(font_for(c), INTER, "{c}");
        }
        // Marks and joiners stay with their letter; spaces with the run that has them.
        assert!(continues('\u{64E}', arabic));
        assert!(continues('\u{301}', INTER));
        assert!(continues('\u{200D}', tifinagh));
        assert!(continues(' ', arabic));
        assert!(!continues('a', arabic));
    }

    #[test]
    fn arabic_joins_and_is_never_tracked() {
        let face = Face::new(id("Noto Sans Arabic"), 700.0, 32.0);
        assert_eq!(
            (face.weight, face.font),
            (400.0, 1),
            "the regular weight only"
        );
        // The letters of a word take their joining forms: two behs joined are not two behs
        // alone. (Noto draws a beh as a body and a dot below, so each is two glyphs.)
        let ids = |glyphs: &[ShapedGlyph]| glyphs.iter().map(|g| g.id).collect::<Vec<_>>();
        let alone = ids(&face.shape("ب", true, 0.0, false));
        let word = face.shape("بب", true, 0.0, false);
        assert!(word.iter().all(|g| g.id != 0));
        assert_ne!(ids(&word), [alone.clone(), alone].concat(), "{word:?}");
        // Tracking would pull the joins apart.
        let tracked = face.shape("بب", true, 0.2, false);
        assert_eq!(tracked, word);
        assert_eq!(face.tracking(0.2), 0.0);
        // Tifinagh letters don't join, so tracking spaces them as it does Latin.
        let face = Face::new(id("Noto Sans Tifinagh"), 400.0, 20.0);
        let plain = face.shape("ⵜⴰⵎ", false, 0.0, false);
        let tracked = face.shape("ⵜⴰⵎ", false, 0.1, false);
        assert!(plain.iter().all(|g| g.id != 0));
        assert!((tracked[2].x - plain[2].x - 0.2).abs() < 1e-5);
    }

    #[test]
    fn outlines_follow_the_weight() {
        let ink = |weight: f32| {
            let face = Face::new(INTER, weight, 20.0);
            let id = face.shape("l", false, 0.0, false)[0].id;
            let mut pen = BoundsPen::new();
            assert!(face.draw(id, &mut pen));
            pen.max[0] - pen.min[0]
        };
        assert!(ink(900.0) > ink(100.0) * 2.0);
        let face = Face::new(INTER, 400.0, 20.0);
        let space = face.shape(" ", false, 0.0, false)[0].id;
        let mut pen = BoundsPen::new();
        face.draw(space, &mut pen);
        assert!(pen.is_empty());
    }
}
