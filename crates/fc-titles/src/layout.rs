//! Text layout: template styles, line breaking within the safe area and block placement.
//!
//! Layout depends only on the frame's aspect ratio, never on its pixel size, so a title is
//! the same picture at 1080p and 4K. Coordinates are in frame heights: (0, 0) is the top-left
//! corner, y grows downwards, and the frame spans `0..aspect` by `0..1`.
//!
//! Each paragraph is split into runs by the Unicode bidirectional algorithm, so right-to-left
//! words (Arabic, Hebrew) read right to left and mixed lines keep each part in order. Runs are
//! split again by font: text is set in Inter, and characters Inter lacks in a bundled fallback
//! for their script (Arabic, Tifinagh; see [`crate::bundled_fonts`]). Characters no bundled
//! font has (Hebrew, CJK, emoji) draw as Inter's missing-glyph box. Lines break where Unicode
//! line breaking allows (spaces, after hyphens, between CJK characters, never at a no-break
//! space). A template's default alignment is mirrored for right-to-left paragraphs.

use std::collections::HashMap;
use std::ops::Range;

use unicode_bidi::BidiInfo;
use unicode_linebreak::linebreaks;

use crate::font::{
    BoundsPen, Face, FontId, INTER, ShapedGlyph, clamp_weight, continues, covers, font_for,
    instance_of, optical_size_for,
};
use crate::spec::{Align, Color, Template, TitleLine, TitleSpec};

/// Characters laid out per title, all lines together; any text beyond is not shown. A title
/// is a few dozen words; the limit bounds the work a damaged or hostile project file can ask
/// for.
pub const MAX_TEXT_CHARS: usize = 4000;

/// The largest font size, as a fraction of the frame height.
const MAX_SIZE: f32 = 0.5;

/// A rectangle in frame heights.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    /// Contains nothing; the identity for [`Rect::union`].
    pub const EMPTY: Rect = Rect {
        x0: f32::INFINITY,
        y0: f32::INFINITY,
        x1: f32::NEG_INFINITY,
        y1: f32::NEG_INFINITY,
    };

    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect { x0, y0, x1, y1 }
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    pub fn width(&self) -> f32 {
        if self.is_empty() {
            0.0
        } else {
            self.x1 - self.x0
        }
    }

    pub fn height(&self) -> f32 {
        if self.is_empty() {
            0.0
        } else {
            self.y1 - self.y0
        }
    }

    pub fn union(&self, other: &Rect) -> Rect {
        Rect {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// True if `other` lies inside this rectangle, allowing `tolerance` on every side.
    pub fn contains(&self, other: &Rect, tolerance: f32) -> bool {
        other.is_empty()
            || (other.x0 >= self.x0 - tolerance
                && other.y0 >= self.y0 - tolerance
                && other.x1 <= self.x1 + tolerance
                && other.y1 <= self.y1 + tolerance)
    }

    pub fn translate(&self, dx: f32, dy: f32) -> Rect {
        Rect::new(self.x0 + dx, self.y0 + dy, self.x1 + dx, self.y1 + dy)
    }

    /// The rectangle in pixels of a frame `frame_height` pixels tall.
    pub fn to_pixels(&self, frame_height: u32) -> Rect {
        let h = frame_height as f32;
        Rect::new(self.x0 * h, self.y0 * h, self.x1 * h, self.y1 * h)
    }
}

/// A title laid out for one frame aspect ratio.
#[derive(Debug, Clone, PartialEq)]
pub struct TitleLayout {
    /// Frame width divided by height.
    pub aspect: f32,
    /// How much the text was shrunk to fit the safe area; 1 when it fits as specified.
    pub scale: f32,
    /// The safe area.
    pub safe: Rect,
    /// The text block: from the capitals of the first line to the descenders of the last,
    /// as wide as the widest line.
    pub text: Rect,
    /// Glyph outline bounds (control-point bounds, so slightly generous).
    pub ink: Rect,
    /// The backing box, if the title has one.
    pub backing: Option<Rect>,
    pub lines: Vec<LayoutLine>,
}

/// One line of text after wrapping.
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutLine {
    /// Index of the [`TitleLine`] this text comes from.
    pub source: usize,
    pub text: String,
    /// Whether its paragraph reads right to left (it starts with a right-to-left letter).
    pub right_to_left: bool,
    /// Left edge of the line's advance box.
    pub x: f32,
    pub baseline: f32,
    /// Advance width, without tracking after the last glyph.
    pub width: f32,
    /// Font size (em), after any shrinking.
    pub size: f32,
    /// Inter's weight and optical size for the line. Glyphs from a fallback font use its
    /// nearest instance (its regular weight, for a font without a weight axis).
    pub weight: f32,
    pub optical_size: f32,
    pub color: Color,
    pub glyphs: Vec<LayoutGlyph>,
}

/// A glyph's pen position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutGlyph {
    /// The font that draws it: an index into [`crate::bundled_fonts`] (0 is Inter).
    pub font: usize,
    pub id: u32,
    /// Horizontal origin, in frame heights from the frame's left edge.
    pub x: f32,
    /// Vertical offset of the origin from the line's baseline (down is positive).
    pub dy: f32,
}

/// Default style for one role (first line, other lines) in a template.
#[derive(Debug, Clone, Copy)]
struct Role {
    weight: f32,
    size: f32,
    tracking: f32,
    uppercase: bool,
    /// Baseline-to-baseline distance for wrapped lines, in em.
    line_height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Vertical {
    Center,
    Bottom,
}

#[derive(Debug, Clone, Copy)]
struct Style {
    primary: Role,
    secondary: Role,
    /// Extra space between lines from different [`TitleLine`]s, in em of the lower line.
    gap: f32,
    align: Align,
    vertical: Vertical,
}

fn template_style(template: &Template) -> Style {
    match template {
        Template::CenteredTitle | Template::Unknown(_) => Style {
            primary: Role {
                weight: 600.0,
                size: 0.075,
                tracking: 0.0,
                uppercase: false,
                line_height: 1.12,
            },
            secondary: Role {
                weight: 400.0,
                size: 0.034,
                tracking: 0.0,
                uppercase: false,
                line_height: 1.3,
            },
            gap: 0.45,
            align: Align::Center,
            vertical: Vertical::Center,
        },
        Template::LowerThird => Style {
            primary: Role {
                weight: 600.0,
                size: 0.044,
                tracking: 0.0,
                uppercase: false,
                line_height: 1.2,
            },
            secondary: Role {
                weight: 400.0,
                size: 0.03,
                tracking: 0.0,
                uppercase: false,
                line_height: 1.3,
            },
            gap: 0.2,
            align: Align::Left,
            vertical: Vertical::Bottom,
        },
        Template::PlaceAndDate => Style {
            primary: Role {
                weight: 600.0,
                size: 0.03,
                tracking: 0.12,
                uppercase: true,
                line_height: 1.3,
            },
            secondary: Role {
                weight: 400.0,
                size: 0.022,
                tracking: 0.1,
                uppercase: true,
                line_height: 1.4,
            },
            gap: 0.35,
            align: Align::Left,
            vertical: Vertical::Bottom,
        },
    }
}

/// The size and weight a line has unless it sets its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LineDefaults {
    /// Font size as a fraction of the frame height, as [`TitleLine::size`].
    pub size: f32,
    pub weight: u16,
}

impl Template {
    /// What line `index` of a title takes from the template.
    pub fn line_defaults(&self, index: usize) -> LineDefaults {
        let role = template_style(self).role(index);
        LineDefaults {
            size: role.size,
            weight: role.weight as u16,
        }
    }
}

impl Style {
    fn role(&self, line: usize) -> Role {
        if line == 0 {
            self.primary
        } else {
            self.secondary
        }
    }
}

/// A line's style after applying template defaults and sanitizing values.
#[derive(Debug, Clone, Copy)]
struct Resolved {
    weight: f32,
    size: f32,
    tracking: f32,
    uppercase: bool,
    line_height: f32,
    color: Color,
}

fn finite_or(value: Option<f32>, default: f32) -> f32 {
    value.filter(|v| v.is_finite()).unwrap_or(default)
}

fn resolve(spec: &TitleSpec, style: &Style, index: usize, line: &TitleLine) -> Resolved {
    let role = style.role(index);
    Resolved {
        weight: clamp_weight(line.weight.map_or(role.weight, f32::from)),
        size: finite_or(line.size, role.size).clamp(0.002, MAX_SIZE),
        tracking: finite_or(line.tracking, role.tracking).clamp(-0.2, 2.0),
        uppercase: line.uppercase.unwrap_or(role.uppercase),
        line_height: role.line_height,
        color: line.color.unwrap_or(spec.color),
    }
}

/// The safe area in frame heights for a frame of the given aspect ratio.
pub fn safe_rect(spec: &TitleSpec, aspect: f32) -> Rect {
    let margin = |m: f32| {
        if m.is_finite() {
            m.clamp(0.0, 0.45)
        } else {
            0.0
        }
    };
    let sa = &spec.safe_area;
    Rect::new(
        margin(sa.left) * aspect,
        margin(sa.top),
        aspect - margin(sa.right) * aspect,
        1.0 - margin(sa.bottom),
    )
}

/// Lays out `spec` for a frame `width` by `height` pixels (only the ratio matters).
///
/// Lines wrap where Unicode allows a break to fit the safe area (inside the backing's
/// padding), with line lengths balanced so a wrapped title doesn't end in a lone word. If a
/// word or the whole block doesn't fit, all text shrinks uniformly until it does; a word
/// that would need to shrink below 30% of its size breaks between letters
/// instead. At most [`MAX_TEXT_CHARS`] characters are laid out.
///
/// Without an explicit [`TitleSpec::align`], each line takes the template's alignment,
/// mirrored if its paragraph reads right to left, and the block sits on the side its first
/// line starts from.
pub fn layout(spec: &TitleSpec, width: u32, height: u32) -> TitleLayout {
    let aspect = if width > 0 && height > 0 {
        width as f32 / height as f32
    } else {
        16.0 / 9.0
    };
    let mut ctx = Context::default();
    let mut scale = 1.0f32;
    let mut attempt = build(spec, aspect, scale, &mut ctx);
    for _ in 0..40 {
        if attempt.fits {
            break;
        }
        let mut next = scale * attempt.shrink.clamp(0.5, 0.995);
        if scale > SPLIT_SCALE {
            // Try breaking long words before shrinking any further.
            next = next.max(SPLIT_SCALE);
        }
        let next = next.max(MIN_SCALE);
        if next >= scale {
            break;
        }
        scale = next;
        attempt = build(spec, aspect, scale, &mut ctx);
    }
    attempt.layout
}

/// Below this fraction of their size, words too wide for the safe area break between
/// letters rather than shrink further.
const SPLIT_SCALE: f32 = 0.3;

/// A floor for the shrink factor, far below anything readable: with at most
/// [`MAX_TEXT_CHARS`] characters, text fits a frame of any common shape long before it.
const MIN_SCALE: f32 = 0.001;

/// Faces and glyph bounds reused across layout attempts.
#[derive(Default)]
struct Context {
    faces: Vec<Face>,
    bounds: HashMap<(usize, u32), Option<[f32; 4]>>,
}

impl Context {
    /// Index of the face of font `font` at (or nearest to) `weight` and `optical_size`,
    /// made on first use, so a fallback font is loaded only for text that needs it.
    fn face(&mut self, font: FontId, weight: f32, optical_size: f32) -> usize {
        let (weight, optical_size) = instance_of(font, weight, optical_size);
        let found = self
            .faces
            .iter()
            .position(|f| f.font == font && f.weight == weight && f.optical_size == optical_size);
        found.unwrap_or_else(|| {
            self.faces.push(Face::new(font, weight, optical_size));
            self.faces.len() - 1
        })
    }

    /// Glyph bounds in em, y up: `[x_min, y_min, x_max, y_max]`.
    fn glyph_bounds(&mut self, face: usize, id: u32) -> Option<[f32; 4]> {
        let faces = &self.faces;
        *self.bounds.entry((face, id)).or_insert_with(|| {
            let face = &faces[face];
            let mut pen = BoundsPen::new();
            face.draw(id, &mut pen);
            (!pen.is_empty()).then(|| {
                let upem = face.units_per_em;
                [
                    pen.min[0] / upem,
                    pen.min[1] / upem,
                    pen.max[0] / upem,
                    pen.max[1] / upem,
                ]
            })
        })
    }
}

/// One wrapped line before placement.
struct Row {
    source: usize,
    text: String,
    /// Inter's face for the line, which sets its metrics.
    face: usize,
    /// Its paragraph reads right to left.
    rtl: bool,
    style: Resolved,
    size: f32,
    glyphs: Vec<FaceGlyph>,
    /// Advance width in em, without trailing tracking.
    width_em: f32,
}

/// A shaped glyph and the face (an index into [`Context::faces`]) it comes from.
#[derive(Debug, Clone, Copy)]
struct FaceGlyph {
    face: usize,
    glyph: ShapedGlyph,
}

/// The same alignment for the other reading direction: start and end swap.
fn mirrored(align: Align) -> Align {
    match align {
        Align::Left => Align::Right,
        Align::Right => Align::Left,
        Align::Center => Align::Center,
    }
}

struct Attempt {
    layout: TitleLayout,
    fits: bool,
    /// Suggested factor to shrink the text by when it doesn't fit.
    shrink: f32,
}

fn build(spec: &TitleSpec, aspect: f32, scale: f32, ctx: &mut Context) -> Attempt {
    let style = template_style(&spec.template);
    let safe = safe_rect(spec, aspect);
    // An explicit alignment holds for every line; the template's default is mirrored for
    // right-to-left paragraphs (a lower third starts on the right for Arabic).
    let align_for = |rtl: bool| match spec.align {
        Some(align) => align,
        None if rtl => mirrored(style.align),
        None => style.align,
    };
    let backing = spec.backing.as_ref();
    let length = |v: f32| {
        if v.is_finite() {
            v.clamp(0.0, 0.5)
        } else {
            0.0
        }
    };
    // The box's padding leaves at least half the safe area for text.
    let pad_x = backing.map_or(0.0, |b| length(b.padding_x).min(0.25 * safe.width()));
    let pad_y = backing.map_or(0.0, |b| length(b.padding_y).min(0.25 * safe.height()));
    let avail_w = (safe.width() - 2.0 * pad_x).max(1e-4);
    let split_words = scale <= SPLIT_SCALE;

    // Wrap every line.
    let mut rows: Vec<Row> = Vec::new();
    let mut budget = MAX_TEXT_CHARS;
    for (index, line) in spec.lines.iter().enumerate() {
        if line.text.trim().is_empty() {
            continue;
        }
        if budget == 0 {
            break;
        }
        let r = resolve(spec, &style, index, line);
        let size = r.size * scale;
        let instance = (r.weight, optical_size_for(size));
        let face = ctx.face(INTER, instance.0, instance.1);
        let text = prepare_text(&line.text, r.uppercase, &mut budget);
        for paragraph in text.split('\n') {
            for wrapped in wrap(ctx, instance, paragraph, &r, avail_w / size, split_words) {
                rows.push(Row {
                    source: index,
                    text: wrapped.text,
                    face,
                    rtl: wrapped.rtl,
                    style: r,
                    size,
                    glyphs: wrapped.glyphs,
                    width_em: wrapped.width_em,
                });
            }
        }
    }

    if rows.is_empty() {
        return Attempt {
            layout: TitleLayout {
                aspect,
                scale,
                safe,
                text: Rect::EMPTY,
                ink: Rect::EMPTY,
                backing: None,
                lines: Vec::new(),
            },
            fits: true,
            shrink: 1.0,
        };
    }

    // Stack the rows: baselines relative to the block's top (the first line's capitals).
    let last = rows.len() - 1;
    let first_cap = ctx.faces[rows[0].face].cap_height * rows[0].size;
    let last_descent = ctx.faces[rows[last].face].descent * rows[last].size;
    let mut baselines = Vec::with_capacity(rows.len());
    let mut baseline = first_cap;
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            let prev = &rows[i - 1];
            let pitch = row.size * row.style.line_height;
            baseline += if prev.source == row.source {
                pitch
            } else {
                0.5 * (prev.size * prev.style.line_height + pitch) + style.gap * row.size
            };
        }
        baselines.push(baseline);
    }
    let block_w = rows
        .iter()
        .map(|r| r.width_em * r.size)
        .fold(0.0f32, f32::max);
    let text = Rect::new(0.0, 0.0, block_w, baselines[last] + last_descent);

    let row_x = |row: &Row| {
        let w = row.width_em * row.size;
        match align_for(row.rtl) {
            Align::Left => 0.0,
            Align::Center => (block_w - w) * 0.5,
            Align::Right => block_w - w,
        }
    };

    // Ink bounds relative to the block.
    let mut ink = Rect::EMPTY;
    for (row, &baseline) in rows.iter().zip(&baselines) {
        let x0 = row_x(row);
        for &FaceGlyph { face, glyph: g } in &row.glyphs {
            if let Some([bx0, by0, bx1, by1]) = ctx.glyph_bounds(face, g.id) {
                let ox = x0 + (g.x + g.x_offset) * row.size;
                let oy = baseline - g.y_offset * row.size;
                ink = ink.union(&Rect::new(
                    ox + bx0 * row.size,
                    oy - by1 * row.size,
                    ox + bx1 * row.size,
                    oy - by0 * row.size,
                ));
            }
        }
    }

    // The box: padding around the capitals and the last baseline, grown for descenders.
    let box_rect = backing.map(|_| {
        let below = pad_y.max(last_descent + 0.25 * pad_y);
        Rect::new(-pad_x, -pad_y, block_w + pad_x, baselines[last] + below)
    });
    let outer = box_rect.unwrap_or(text);
    let extent = outer.union(&ink);

    // Place the block in the safe area, on the side its first line starts from.
    let cx = |r: &Rect| 0.5 * (r.x0 + r.x1);
    let mut dx = match align_for(rows[0].rtl) {
        Align::Left => safe.x0 - outer.x0,
        Align::Center => cx(&safe) - cx(&outer),
        Align::Right => safe.x1 - outer.x1,
    };
    let mut dy = match style.vertical {
        Vertical::Bottom => safe.y1 - outer.y1,
        Vertical::Center => {
            // Center the capitals-to-baseline span, which reads as the optical middle.
            let optical = match box_rect {
                Some(b) => 0.5 * (b.y0 + b.y1),
                None => 0.5 * baselines[last],
            };
            0.5 * (safe.y0 + safe.y1) - optical
        }
    };
    // Keep the ink (accents, overhangs) inside the safe area too.
    let placed = extent.translate(dx, dy);
    dx += nudge(placed.x0, placed.x1, safe.x0, safe.x1);
    dy += nudge(placed.y0, placed.y1, safe.y0, safe.y1);

    let fits_w = extent.width() <= safe.width() + 1e-5;
    let fits_h = extent.height() <= safe.height() + 1e-5;
    let shrink = {
        let text_w = extent.width() - 2.0 * pad_x;
        let text_h = extent.height() - (outer.height() - text.height()).max(0.0);
        let room_h = safe.height() - (outer.height() - text.height()).max(0.0);
        let rw = if fits_w {
            1.0
        } else {
            avail_w / text_w.max(1e-6)
        };
        let rh = if fits_h {
            1.0
        } else {
            (room_h.max(1e-6) / text_h.max(1e-6)).sqrt()
        };
        rw.min(rh)
    };

    let lines = rows
        .into_iter()
        .zip(baselines)
        .map(|(row, baseline)| {
            let x = row_x(&row) + dx;
            let face = &ctx.faces[row.face];
            LayoutLine {
                source: row.source,
                right_to_left: row.rtl,
                x,
                baseline: baseline + dy,
                width: row.width_em * row.size,
                size: row.size,
                weight: face.weight,
                optical_size: face.optical_size,
                color: row.style.color,
                glyphs: row
                    .glyphs
                    .iter()
                    .filter(|g| {
                        ctx.bounds
                            .get(&(g.face, g.glyph.id))
                            .is_some_and(Option::is_some)
                    })
                    .map(|&FaceGlyph { face, glyph: g }| LayoutGlyph {
                        font: ctx.faces[face].font,
                        id: g.id,
                        x: x + (g.x + g.x_offset) * row.size,
                        dy: -g.y_offset * row.size,
                    })
                    .collect(),
                text: row.text,
            }
        })
        .collect();

    Attempt {
        layout: TitleLayout {
            aspect,
            scale,
            safe,
            text: text.translate(dx, dy),
            ink: ink.translate(dx, dy),
            backing: box_rect.map(|b| b.translate(dx, dy)),
            lines,
        },
        fits: fits_w && fits_h,
        shrink,
    }
}

/// How far to move the span `lo..hi` to bring it inside `min..max` (top/left wins when it
/// can't fit).
fn nudge(lo: f32, hi: f32, min: f32, max: f32) -> f32 {
    if lo < min {
        min - lo
    } else if hi > max {
        (max - hi).max(min - lo)
    } else {
        0.0
    }
}

/// The text of one title line as laid out: capitals if the style asks for them, tabs as
/// spaces, every kind of line break as `\n`, other control characters dropped, and at most
/// `budget` characters (the budget shrinks by what is used).
fn prepare_text(text: &str, uppercase: bool, budget: &mut usize) -> String {
    let mut out = String::with_capacity(text.len().min(*budget * 4));
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if *budget == 0 {
            break;
        }
        let c = match c {
            '\r' => {
                chars.next_if_eq(&'\n');
                '\n'
            }
            '\n' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}' => '\n',
            '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        out.push(c);
        *budget -= 1;
    }
    if uppercase { out.to_uppercase() } else { out }
}

/// One line of a paragraph after wrapping, shaped in visual order.
struct Wrapped {
    text: String,
    /// The paragraph reads right to left.
    rtl: bool,
    glyphs: Vec<FaceGlyph>,
    /// Advance width in em, without trailing tracking.
    width_em: f32,
}

/// Text between two break opportunities: `start..end` is the word, `end..next` the spaces
/// after it.
#[derive(Debug, Clone, Copy)]
struct Piece {
    start: usize,
    end: usize,
    next: usize,
    /// Advance of the word and of its spaces, in em (tracking included).
    width: f32,
    space: f32,
}

/// Breaks one paragraph into lines no wider than `max_w` em where possible, balanced so
/// the last line isn't a lone word, and shapes each line. Lines break only where Unicode
/// line breaking allows; with `split_words`, a word wider than `max_w` also breaks between
/// letters. A paragraph without text is one empty line.
///
/// Text is set in Inter at `instance` (weight and optical size), and runs of characters
/// Inter lacks in a fallback font ([`font_runs`]).
fn wrap(
    ctx: &mut Context,
    instance: (f32, f32),
    text: &str,
    style: &Resolved,
    max_w: f32,
    split_words: bool,
) -> Vec<Wrapped> {
    let text = text.trim_matches(char::is_whitespace);
    if text.is_empty() {
        return vec![Wrapped {
            text: String::new(),
            rtl: false,
            glyphs: Vec::new(),
            width_em: 0.0,
        }];
    }
    let bidi = BidiInfo::new(text, None);
    let fonts = font_runs(text, &bidi);
    let shaping = Shaping {
        text,
        bidi: &bidi,
        fonts: &fonts,
        instance,
        style,
    };
    let clusters = shaping.measure_clusters(ctx);

    // Words between break opportunities, measured from the clusters they contain.
    let mut pieces = Vec::new();
    let mut start = 0;
    for (pos, _) in linebreaks(text) {
        if pos > start {
            let end = start + text[start..pos].trim_end_matches(char::is_whitespace).len();
            pieces.push(Piece {
                start,
                end,
                next: pos,
                width: 0.0,
                space: 0.0,
            });
            start = pos;
        }
    }
    let mut k = 0;
    for &(byte, advance) in &clusters {
        while k + 1 < pieces.len() && byte >= pieces[k].next {
            k += 1;
        }
        if byte < pieces[k].end {
            pieces[k].width += advance;
        } else {
            pieces[k].space += advance;
        }
    }
    if split_words {
        pieces = split_wide_words(&pieces, &clusters, max_w + style.tracking);
    }

    let fits = |width: f32, max_w: f32| width - style.tracking <= max_w + 1e-6;
    let greedy = |max_w: f32| -> Vec<(usize, usize)> {
        let mut lines = Vec::new();
        let mut first = 0;
        let mut width = pieces[0].width;
        for k in 1..pieces.len() {
            let candidate = width + pieces[k - 1].space + pieces[k].width;
            if fits(candidate, max_w) {
                width = candidate;
            } else {
                lines.push((first, k));
                first = k;
                width = pieces[k].width;
            }
        }
        lines.push((first, pieces.len()));
        lines
    };

    let mut lines = greedy(max_w);
    if lines.len() >= 2 {
        // Balance: the narrowest width that still needs no more lines.
        let widest = pieces.iter().fold(0.0f32, |a, p| a.max(p.width)) - style.tracking;
        let (mut lo, mut hi) = (widest.min(max_w), max_w);
        for _ in 0..24 {
            let mid = 0.5 * (lo + hi);
            if greedy(mid).len() <= lines.len() {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        lines = greedy(hi);
    }
    lines
        .into_iter()
        .map(|(first, last)| {
            let range = pieces[first].start..pieces[last - 1].end;
            shaping.shape_line(ctx, range)
        })
        .collect()
}

/// The font of each part of a paragraph, as (byte range, font) runs in text order. A
/// character keeps the font of the one before it at the same bidi level where it can (a
/// mark on its letter, a space inside an Arabic phrase; see [`continues`]), and otherwise
/// takes its own ([`font_for`]): Inter, or the fallback for its script when Inter lacks it.
/// Computed once per paragraph, so measuring and shaping agree.
fn font_runs(text: &str, bidi: &BidiInfo) -> Vec<(Range<usize>, FontId)> {
    let mut runs: Vec<(Range<usize>, FontId)> = Vec::new();
    for (i, c) in text.char_indices() {
        let same_level = i > 0 && bidi.levels[i - 1] == bidi.levels[i];
        let font = match runs.last() {
            Some(&(_, previous)) if same_level && continues(c, previous) => previous,
            _ => font_for(c),
        };
        let end = i + c.len_utf8();
        match runs.last_mut() {
            Some((range, f)) if *f == font => range.end = end,
            _ => runs.push((i..end, font)),
        }
    }
    runs
}

/// The parts of `range` in one font each, in text order.
fn font_pieces(
    fonts: &[(Range<usize>, FontId)],
    range: Range<usize>,
) -> impl Iterator<Item = (Range<usize>, FontId)> + '_ {
    let first = fonts.partition_point(|(r, _)| r.end <= range.start);
    fonts[first..]
        .iter()
        .take_while(move |(r, _)| r.start < range.end)
        .map(move |(r, font)| (r.start.max(range.start)..r.end.min(range.end), *font))
}

/// A paragraph ready to shape: its text, bidi levels and font runs, in one style.
struct Shaping<'a> {
    text: &'a str,
    bidi: &'a BidiInfo<'a>,
    fonts: &'a [(Range<usize>, FontId)],
    /// Inter's weight and optical size for the paragraph.
    instance: (f32, f32),
    style: &'a Resolved,
}

impl Shaping<'_> {
    /// Shapes `text` (a part of the paragraph or a hyphen) in `font`, in one direction.
    fn shape(
        &self,
        ctx: &mut Context,
        font: FontId,
        text: &str,
        rtl: bool,
    ) -> (usize, Vec<ShapedGlyph>) {
        let face = ctx.face(font, self.instance.0, self.instance.1);
        let style = self.style;
        let glyphs = ctx.faces[face].shape(text, rtl, style.tracking, style.uppercase);
        (face, glyphs)
    }

    /// The advance of every cluster in em, by the byte offset where the cluster starts, in
    /// text order. Each bidi run is shaped in its own direction, each part of it in its font.
    fn measure_clusters(&self, ctx: &mut Context) -> Vec<(usize, f32)> {
        let (text, levels) = (self.text, &self.bidi.levels);
        let mut clusters: Vec<(usize, f32)> = Vec::new();
        let mut start = 0;
        while start < text.len() {
            let level = levels[start];
            let end = (start..text.len())
                .find(|&i| levels[i] != level)
                .unwrap_or(text.len());
            for (piece, font) in font_pieces(self.fonts, start..end) {
                let (_, shaped) = self.shape(ctx, font, &text[piece.clone()], level.is_rtl());
                let mut run: Vec<(usize, f32)> = shaped
                    .iter()
                    .map(|g| (piece.start + g.cluster as usize, g.advance))
                    .collect();
                run.sort_by_key(|&(byte, _)| byte);
                for (byte, advance) in run {
                    match clusters.last_mut() {
                        Some(last) if last.0 == byte => last.1 += advance,
                        _ => clusters.push((byte, advance)),
                    }
                }
            }
            start = end;
        }
        clusters
    }

    /// Shapes the line `range` of the paragraph: its bidi runs in visual order, each in its
    /// own direction and each part of a run in its font. A line broken at a soft hyphen
    /// shows a hyphen, from Inter if the part's font has none.
    fn shape_line(&self, ctx: &mut Context, range: Range<usize>) -> Wrapped {
        let (text, bidi) = (self.text, self.bidi);
        let rtl = bidi.paragraphs[0].level.is_rtl();
        let line = &text[range.clone()];
        if line.is_empty() {
            return Wrapped {
                text: String::new(),
                rtl,
                glyphs: Vec::new(),
                width_em: 0.0,
            };
        }
        let hyphenate = range.end < text.len() && line.ends_with(SOFT_HYPHEN);
        let (levels, runs) = bidi.visual_runs(&bidi.paragraphs[0], range.clone());
        let mut glyphs: Vec<FaceGlyph> = Vec::new();
        let mut x = 0.0f32;
        // Tracking after the rightmost glyph, which the line's width leaves out.
        let mut trailing = 0.0f32;
        let mut place = |ctx: &mut Context, font: FontId, part: &str, rtl: bool| {
            let (face, shaped) = self.shape(ctx, font, part, rtl);
            if shaped.is_empty() {
                return;
            }
            let advance: f32 = shaped.iter().map(|g| g.advance).sum();
            glyphs.extend(shaped.into_iter().map(|g| FaceGlyph {
                face,
                glyph: ShapedGlyph { x: g.x + x, ..g },
            }));
            x += advance;
            trailing = ctx.faces[face].tracking(self.style.tracking);
        };
        for run in runs {
            let run_rtl = levels[run.start].is_rtl();
            let mut pieces: Vec<(Range<usize>, FontId)> =
                font_pieces(self.fonts, run.clone()).collect();
            if run_rtl {
                // Logical order reversed: the first part of a right-to-left run is drawn
                // rightmost.
                pieces.reverse();
            }
            for (piece, font) in pieces {
                let part = &text[piece.clone()];
                if !(hyphenate && piece.end == range.end) {
                    place(ctx, font, part, run_rtl);
                    continue;
                }
                let stem = &part[..part.len() - SOFT_HYPHEN.len_utf8()];
                if covers(font, '-') {
                    place(ctx, font, &format!("{stem}-"), run_rtl);
                } else if run_rtl {
                    // The hyphen ends the part, which is on its left.
                    place(ctx, INTER, "-", false);
                    place(ctx, font, stem, run_rtl);
                } else {
                    place(ctx, font, stem, run_rtl);
                    place(ctx, INTER, "-", false);
                }
            }
        }
        let width_em = if glyphs.is_empty() { 0.0 } else { x - trailing };
        Wrapped {
            text: line.to_owned(),
            rtl,
            glyphs,
            width_em,
        }
    }
}

const SOFT_HYPHEN: char = '\u{ad}';

/// Splits words wider than `limit` em between clusters (letters with their marks).
fn split_wide_words(pieces: &[Piece], clusters: &[(usize, f32)], limit: f32) -> Vec<Piece> {
    let mut out = Vec::with_capacity(pieces.len());
    for piece in pieces {
        if piece.width <= limit {
            out.push(*piece);
            continue;
        }
        let first = clusters.partition_point(|c| c.0 < piece.start);
        let mut start = piece.start;
        let mut width = 0.0f32;
        for &(byte, advance) in clusters[first..].iter().take_while(|c| c.0 < piece.end) {
            if byte > start && width + advance > limit {
                out.push(Piece {
                    start,
                    end: byte,
                    next: byte,
                    width,
                    space: 0.0,
                });
                start = byte;
                width = 0.0;
            }
            width += advance;
        }
        out.push(Piece {
            start,
            width,
            ..*piece
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{Backing, SafeArea, TitleLine};

    fn spec(template: Template, lines: &[&str]) -> TitleSpec {
        TitleSpec::new(template, lines.iter().copied())
    }

    /// The defaults the editor shows are the ones the layout uses.
    #[test]
    fn line_defaults_are_what_unset_lines_get() {
        for template in [
            Template::CenteredTitle,
            Template::LowerThird,
            Template::PlaceAndDate,
            Template::Unknown("orbit".into()),
        ] {
            let l = layout(
                &TitleSpec::new(template.clone(), ["Fez", "June"]),
                1920,
                1080,
            );
            assert_eq!(l.scale, 1.0);
            for line in &l.lines {
                let d = template.line_defaults(line.source);
                assert_eq!((line.size, line.weight), (d.size, f32::from(d.weight)));
            }
        }
    }

    #[test]
    fn layout_metrics_are_deterministic() {
        let title = spec(Template::CenteredTitle, &["Morocco", "Summer 2026"]);
        let a = layout(&title, 1920, 1080);
        let b = layout(&title, 3840, 2160);
        assert_eq!(a, b, "layout depends only on the aspect ratio");
        assert_eq!(a.scale, 1.0);
        assert_eq!(a.lines.len(), 2);
        let [title_line, subtitle] = [&a.lines[0], &a.lines[1]];
        assert_eq!(title_line.text, "Morocco");
        assert_eq!(title_line.size, 0.075);
        assert_eq!(title_line.weight, 600.0);
        assert_eq!(title_line.optical_size, 32.0);
        assert_eq!(subtitle.weight, 400.0);
        // Pinned metrics (frame heights). These change only if the font, shaping or the
        // template styles change.
        let expected = [
            (title_line.width, 0.302_241_33),
            (title_line.x, 0.737_768_23),
            (title_line.baseline, 0.487_582_7),
            (subtitle.width, 0.216_700_21),
            (subtitle.baseline, 0.566_982_75),
        ];
        let got: Vec<f32> = expected.iter().map(|e| e.0).collect();
        for (got_one, want) in &expected {
            assert!((got_one - want).abs() < 2e-6, "got {got:?}");
        }
        // Centered lines share a center.
        let center = |l: &LayoutLine| l.x + l.width * 0.5;
        assert!((center(title_line) - 16.0 / 9.0 * 0.5).abs() < 1e-5);
        assert!((center(subtitle) - center(title_line)).abs() < 1e-5);
    }

    #[test]
    fn long_lines_wrap_and_balance() {
        let text = "A long walk along the walls of Essaouira at the end of a windy day";
        let title = spec(Template::CenteredTitle, &[text]);
        let l = layout(&title, 1920, 1080);
        assert!(l.lines.len() >= 2, "{:?}", l.lines.len());
        assert_eq!(l.scale, 1.0);
        let words: Vec<String> = l.lines.iter().map(|l| l.text.clone()).collect();
        assert_eq!(words.join(" "), text);
        let widths: Vec<f32> = l.lines.iter().map(|l| l.width).collect();
        let (min, max) = widths
            .iter()
            .fold((f32::MAX, 0.0f32), |(a, b), &w| (a.min(w), b.max(w)));
        assert!(min > max * 0.6, "balanced lines: {widths:?}");
        assert!(l.safe.contains(&l.ink, 1e-5));
        // Wrapped lines of one text line sit one line height apart.
        let pitch = l.lines[1].baseline - l.lines[0].baseline;
        assert!((pitch - 0.075 * 1.12).abs() < 1e-5, "{pitch}");
    }

    #[test]
    fn explicit_breaks_are_kept() {
        let title = spec(Template::LowerThird, &["Amina\nHaddad", "Guide"]);
        let l = layout(&title, 1920, 1080);
        let texts: Vec<&str> = l.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["Amina", "Haddad", "Guide"]);
    }

    #[test]
    fn oversized_words_shrink_the_title() {
        let title = spec(
            Template::CenteredTitle,
            &["Supercalifragilisticexpialidocious"],
        );
        let l = layout(&title, 1080, 1920);
        assert!(l.scale < 1.0 && l.scale > 0.3, "{}", l.scale);
        assert!(l.safe.contains(&l.ink, 1e-5));
        assert_eq!(l.lines.len(), 1);
        assert!(l.ink.width() > l.safe.width() * 0.9, "shrinks just enough");
    }

    #[test]
    fn lower_thirds_sit_on_the_safe_area() {
        let mut title = spec(Template::LowerThird, &["Amina Haddad", "Guide, Essaouira"]);
        let l = layout(&title, 1920, 1080);
        let b = l.backing.unwrap();
        assert!((b.x0 - l.safe.x0).abs() < 1e-6);
        assert!((b.y1 - l.safe.y1).abs() < 1e-6);
        assert!(b.contains(&l.ink, 1e-6), "box {b:?} ink {:?}", l.ink);
        assert_eq!(l.lines[0].weight, 600.0);
        assert_eq!(l.lines[1].weight, 400.0);

        title.align = Some(Align::Right);
        title.backing = None;
        let l = layout(&title, 1920, 1080);
        assert!((l.text.x1 - l.safe.x1).abs() < 1e-6);
        for line in &l.lines {
            assert!((line.x + line.width - l.safe.x1).abs() < 1e-5);
        }
    }

    #[test]
    fn place_and_date_is_tracked_capitals() {
        let title = spec(
            Template::PlaceAndDate,
            &["Essaouira, Morocco", "12 June 2026"],
        );
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.lines[0].text, "ESSAOUIRA, MOROCCO");
        assert_eq!(l.lines[1].text, "12 JUNE 2026");
        assert!(l.lines[0].size > l.lines[1].size);
        // The display design is chosen by size relative to the frame.
        assert!(l.lines[1].optical_size < l.lines[0].optical_size);
    }

    #[test]
    fn line_overrides_apply() {
        let mut title = spec(Template::CenteredTitle, &[]);
        title.lines = vec![
            TitleLine::new("Morocco").weight(800).size(0.1),
            TitleLine::new("Summer").color(crate::Color::rgb(255, 200, 0)),
        ];
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.lines[0].weight, 800.0);
        assert_eq!(l.lines[0].size, 0.1);
        assert_eq!(l.lines[1].color, crate::Color::rgb(255, 200, 0));
        assert_eq!(l.lines[0].color, crate::Color::WHITE);
    }

    #[test]
    fn empty_titles_lay_out_to_nothing() {
        let title = spec(Template::LowerThird, &["", "  "]);
        let l = layout(&title, 1920, 1080);
        assert!(l.lines.is_empty());
        assert!(l.ink.is_empty());
        assert_eq!(l.backing, None);
    }

    #[test]
    fn zero_margins_and_big_padding_still_fit() {
        let mut title = spec(Template::LowerThird, &["Amina Haddad"]);
        title.safe_area = SafeArea::uniform(0.0);
        title.backing = Some(Backing {
            padding_x: 0.2,
            padding_y: 0.1,
            ..Backing::default()
        });
        let l = layout(&title, 1440, 1080);
        assert!(l.safe.contains(&l.backing.unwrap(), 1e-5));
        assert!(l.safe.contains(&l.ink, 1e-5));
        // Absurd padding is held to a quarter of the safe area, so the text keeps its size.
        title.backing.as_mut().unwrap().padding_x = 1e9;
        title.backing.as_mut().unwrap().padding_y = 1e9;
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.scale, 1.0);
        assert!(l.safe.contains(&l.backing.unwrap(), 1e-5));
    }

    fn font_id(family: &str) -> FontId {
        crate::bundled_fonts()
            .iter()
            .position(|f| f.family == family)
            .unwrap()
    }

    /// Glyph ids of `text` shaped alone in `font` and one direction, in visual order,
    /// without spaces.
    fn ids_in(line: &LayoutLine, font: FontId, text: &str, rtl: bool) -> Vec<(FontId, u32)> {
        let face = Face::new(font, line.weight, line.optical_size);
        face.shape(text, rtl, 0.0, false)
            .iter()
            .map(|g| (font, g.id))
            .filter(|&(_, id)| {
                let mut pen = BoundsPen::new();
                face.draw(id, &mut pen);
                !pen.is_empty()
            })
            .collect()
    }

    /// Inter's glyph ids of `text` shaped alone, left to right, without spaces.
    fn ids(line: &LayoutLine, text: &str) -> Vec<u32> {
        ids_in(line, INTER, text, false)
            .into_iter()
            .map(|(_, id)| id)
            .collect()
    }

    fn line_ids(line: &LayoutLine) -> Vec<u32> {
        line.glyphs.iter().map(|g| g.id).collect()
    }

    fn line_glyphs(line: &LayoutLine) -> Vec<(FontId, u32)> {
        line.glyphs.iter().map(|g| (g.font, g.id)).collect()
    }

    #[test]
    fn right_to_left_lines_keep_latin_words_in_reading_order() {
        // An Arabic place name first makes the paragraph right to left: the Latin word sits
        // on the left, spelled left to right, and the Arabic, shaped right to left in its
        // fallback font with its letters joined, on the right. Shaping the whole line right
        // to left would spell "ariuoassE".
        let title = spec(Template::CenteredTitle, &["الصويرة Essaouira"]);
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.lines.len(), 1);
        let line = &l.lines[0];
        assert!(line.right_to_left);
        let mut want = ids_in(line, INTER, "Essaouira", false);
        want.extend(ids_in(line, font_id("Noto Sans Arabic"), "الصويرة", true));
        assert_eq!(line_glyphs(line), want);
        // The Latin word runs left to right, and the whole Arabic word (its dots are marks,
        // offset onto their letters) sits to its right.
        let latin = ids(line, "Essaouira").len();
        assert!(line.glyphs[..latin].windows(2).all(|g| g[0].x < g[1].x));
        assert!(
            line.glyphs[latin..]
                .iter()
                .all(|g| g.x > line.glyphs[latin - 1].x)
        );
    }

    #[test]
    fn mixed_direction_lines_follow_the_bidi_algorithm() {
        // In a left-to-right line, the Arabic word reads right to left and the year that
        // follows it belongs to it (it shows on its left), as in any browser.
        let title = spec(Template::CenteredTitle, &["Essaouira الصويرة 2026"]);
        let l = layout(&title, 1920, 1080);
        let line = &l.lines[0];
        assert!(!line.right_to_left);
        let mut want = ids_in(line, INTER, "Essaouira", false);
        want.extend(ids_in(line, INTER, "2026", false));
        want.extend(ids_in(line, font_id("Noto Sans Arabic"), "الصويرة", true));
        assert_eq!(line_glyphs(line), want);
        // Hebrew takes the same path, as missing-glyph boxes: no bundled font has it.
        let title = spec(Template::LowerThird, &["ירושלים 3", "Old City"]);
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.lines.len(), 2);
        assert_eq!(l.lines[0].glyphs.len(), 8);
        assert_eq!(line_ids(&l.lines[0])[1..], [0; 7]);
    }

    #[test]
    fn fallback_fonts_set_the_scripts_inter_lacks() {
        let (arabic, tifinagh) = (font_id("Noto Sans Arabic"), font_id("Noto Sans Tifinagh"));
        // Place and date: tracked capitals in Latin and Tifinagh, the Arabic untracked so its
        // letters stay joined.
        let title = spec(
            Template::PlaceAndDate,
            &["Essaouira · الصويرة · ⵙⵡⵉⵔⴰ", "12 June 2026"],
        );
        let l = layout(&title, 1920, 1080);
        let line = &l.lines[0];
        assert!(line.glyphs.iter().all(|g| g.id != 0), "no boxes");
        let fonts = |font| line.glyphs.iter().filter(move |g| g.font == font);
        assert_eq!(fonts(tifinagh).count(), 5);
        let joined: Vec<(FontId, u32)> = fonts(arabic).map(|g| (g.font, g.id)).collect();
        assert_eq!(joined, ids_in(line, arabic, "الصويرة", true));
        let advance = |glyphs: Vec<&LayoutGlyph>| glyphs[glyphs.len() - 1].x - glyphs[0].x;
        let face = Face::new(arabic, line.weight, line.optical_size);
        let untracked: Vec<ShapedGlyph> = face.shape("الصويرة", true, 0.0, false);
        let span = untracked[untracked.len() - 1].x + untracked[untracked.len() - 1].x_offset
            - untracked[0].x
            - untracked[0].x_offset;
        assert!((advance(fonts(arabic).collect()) - span * line.size).abs() < 1e-5);
        assert!(l.safe.contains(&l.ink, 1e-5));

        // A long Arabic sentence wraps like any other and stays in the safe area.
        let sentence =
            "مشينا طويلا على أسوار الصويرة في نهاية يوم عاصف ثم جلسنا قرب الميناء حتى غروب الشمس";
        let l = layout(&spec(Template::CenteredTitle, &[sentence]), 1920, 1080);
        assert!(l.lines.len() >= 2);
        assert_eq!(l.scale, 1.0);
        assert!(l.lines.iter().all(|line| line.right_to_left));
        assert!(
            l.lines
                .iter()
                .flat_map(|line| &line.glyphs)
                .all(|g| g.font == arabic && g.id != 0)
        );
        assert!(l.safe.contains(&l.ink, 1e-5));
    }

    /// Characters that belong to no script or to several stay with the Arabic around them:
    /// vowel marks and a shadda on their letters, the Arabic comma, a zero-width non-joiner
    /// in a Persian word and a zero-width joiner holding a letter in its joining form. Arabic
    /// digits take the Arabic font and read left to right; Western digits stay in Inter.
    #[test]
    fn marks_joiners_and_shared_characters_stay_with_arabic() {
        let arabic = font_id("Noto Sans Arabic");
        let phrase = "مُحَمَّد، الصويرة";
        let persian = "می\u{200C}خواهم";
        let joined = "ل\u{200D}";
        let digits = "١٢";
        let text = format!("{phrase} {persian} {digits} 2026 {joined}");
        let l = layout(&spec(Template::CenteredTitle, &[&text]), 1920, 1080);
        assert_eq!(l.lines.len(), 1);
        let line = &l.lines[0];
        assert!(line.right_to_left);
        assert!(line.glyphs.iter().all(|g| g.id != 0), "no boxes: {line:?}");
        let glyphs = line_glyphs(line);
        let contains = |part: &[(FontId, u32)]| glyphs.windows(part.len()).any(|w| w == part);
        // Each part is one run of the Arabic font, shaped as a whole.
        for (part, rtl) in [
            (phrase, true),
            (persian, true),
            (joined, true),
            (digits, false),
        ] {
            let alone = ids_in(line, arabic, part, rtl);
            assert!(!alone.is_empty() && contains(&alone), "{part}: {glyphs:?}");
        }
        // The joiner keeps the lam in its initial form; the non-joiner breaks the word.
        let lam = ids_in(line, arabic, "ل", true);
        assert_ne!(ids_in(line, arabic, joined, true), lam);
        let broken = [
            ids_in(line, arabic, "خواهم", true),
            ids_in(line, arabic, "می", true),
        ];
        assert_eq!(ids_in(line, arabic, persian, true), broken.concat());
        // Only the Western year is in Inter.
        let latin: Vec<_> = glyphs.iter().filter(|g| g.0 == INTER).copied().collect();
        assert_eq!(latin, ids_in(line, INTER, "2026", false));
    }

    #[test]
    fn default_alignment_is_mirrored_for_right_to_left_text() {
        let right_edge = |l: &TitleLayout, line: &LayoutLine| line.x + line.width - l.safe.x1;
        // A lower third in Arabic starts on the right.
        let arabic = ["أمينة حداد", "مرشدة، الصويرة"];
        let mut title = spec(Template::LowerThird, &arabic);
        title.backing = None;
        let l = layout(&title, 1920, 1080);
        for line in &l.lines {
            assert!(line.right_to_left);
            assert!(right_edge(&l, line).abs() < 1e-5, "{line:?}");
        }
        // With its box, the box moves to the right too.
        title.backing = Some(Backing::default());
        let l = layout(&title, 1920, 1080);
        assert!((l.backing.unwrap().x1 - l.safe.x1).abs() < 1e-6);
        assert!(l.backing.unwrap().contains(&l.ink, 1e-6));
        // An explicit alignment stays as written.
        title.backing = None;
        title.align = Some(Align::Left);
        let l = layout(&title, 1920, 1080);
        for line in &l.lines {
            assert!((line.x - l.safe.x0).abs() < 1e-5, "{line:?}");
        }
        // Centered stays centered.
        let l = layout(&spec(Template::CenteredTitle, &arabic), 1920, 1080);
        for line in &l.lines {
            assert!((line.x + 0.5 * line.width - 16.0 / 9.0 * 0.5).abs() < 1e-5);
        }
        // Mixed lines: the block sits where its first line starts (left, for a Latin name)
        // and each line starts on its own side of the block.
        let mut title = spec(Template::LowerThird, &["Amina Haddad", arabic[1]]);
        title.backing = None;
        let l = layout(&title, 1920, 1080);
        let [name, role] = [&l.lines[0], &l.lines[1]];
        assert!(!name.right_to_left && role.right_to_left);
        assert!((name.x - l.safe.x0).abs() < 1e-5);
        assert!((role.x + role.width - l.text.x1).abs() < 1e-5);
    }

    #[test]
    fn cjk_text_wraps_between_characters() {
        let text = "東京タワーから見た夜景はとても美しかったです東京タワーから見た夜景はとても美しかったです";
        let title = spec(Template::CenteredTitle, &[text]);
        let l = layout(&title, 1920, 1080);
        assert_eq!(l.scale, 1.0, "wraps instead of shrinking");
        assert!(l.lines.len() >= 2);
        let joined: String = l.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(joined, text);
        assert!(l.safe.contains(&l.ink, 1e-5));
    }

    #[test]
    fn no_break_spaces_hold_words_together() {
        let date = "12\u{a0}June\u{a0}2026";
        let text = format!("Filmed on {date} in Essaouira, edited on {date} in Marrakesh");
        for (w, h) in [(1080, 1920), (1440, 1080)] {
            let title = spec(Template::LowerThird, &[&text]);
            let l = layout(&title, w, h);
            assert!(l.lines.len() >= 2);
            let hits = l.lines.iter().filter(|l| l.text.contains(date)).count();
            assert_eq!(
                hits,
                2,
                "{:?}",
                l.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn long_words_break_rather_than_vanish() {
        // A web address breaks after its slashes at full size.
        let url = "https://www.example.com/a/very/long/path/that/never/ends/and/keeps/going/on";
        let l = layout(&spec(Template::CenteredTitle, &[url]), 1920, 1080);
        assert_eq!(l.scale, 1.0);
        assert!(l.lines.len() >= 2);
        assert!(l.lines[0].text.ends_with('/'));
        assert_eq!(
            l.lines.iter().map(|l| l.text.as_str()).collect::<String>(),
            url
        );

        // A word with no break opportunity shrinks to 30% of its size, then breaks between
        // letters, and still fits the safe area.
        let word = "abcdefghij".repeat(30);
        let l = layout(&spec(Template::CenteredTitle, &[&word]), 1920, 1080);
        assert_eq!(l.scale, SPLIT_SCALE);
        assert!(l.lines.len() >= 2);
        assert_eq!(
            l.lines.iter().map(|l| l.text.as_str()).collect::<String>(),
            word
        );
        assert!(l.safe.contains(&l.ink, 1e-5));
    }

    #[test]
    fn soft_hyphens_show_only_where_a_line_breaks() {
        let word = "Donaudampfschifffahrts\u{ad}gesellschafts\u{ad}kapitänsmützenabzeichen";
        let l = layout(&spec(Template::CenteredTitle, &[word]), 1920, 1080);
        assert!(l.lines.len() >= 2, "{:?}", l.lines.len());
        let hyphen = ids(&l.lines[0], "-")[0];
        for line in &l.lines[..l.lines.len() - 1] {
            assert_eq!(line.glyphs.last().unwrap().id, hyphen);
        }
        assert_ne!(l.lines.last().unwrap().glyphs.last().unwrap().id, hyphen);
    }

    #[test]
    fn enormous_text_is_capped() {
        let text = "word ".repeat(20_000);
        let l = layout(&spec(Template::CenteredTitle, &[&text]), 1920, 1080);
        let chars: usize = l.lines.iter().map(|l| l.text.chars().count() + 1).sum();
        assert!(chars <= MAX_TEXT_CHARS + 1, "{chars}");
        assert!(l.safe.contains(&l.ink, 1e-5));
        // Thousands of empty lines shrink to fit rather than run off the frame.
        let blank = "\n".repeat(10_000) + "end";
        let l = layout(
            &spec(Template::CenteredTitle, &["start", &blank]),
            1920,
            1080,
        );
        assert!(l.safe.contains(&l.ink, 1e-5));
    }

    #[test]
    fn controls_and_odd_breaks_are_cleaned() {
        let title = spec(
            Template::LowerThird,
            &[
                "Amina\tHaddad\u{7}",
                "Guide\r\nEssaouira\u{2028}Morocco\rMaroc",
            ],
        );
        let l = layout(&title, 1920, 1080);
        let texts: Vec<&str> = l.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            ["Amina Haddad", "Guide", "Essaouira", "Morocco", "Maroc"]
        );
        // No missing-glyph boxes for the tab or the bell.
        assert!(l.lines[0].glyphs.iter().all(|g| g.id != 0));
    }

    #[test]
    fn hostile_numbers_are_clamped() {
        let mut title = spec(Template::CenteredTitle, &["Big", "small"]);
        title.lines[0].size = Some(1e30);
        title.lines[0].tracking = Some(f32::NAN);
        title.lines[1].size = Some(-3.0);
        title.lines[1].tracking = Some(f32::INFINITY);
        title.lines[1].weight = Some(u16::MAX);
        title.safe_area.left = -5.0;
        title.safe_area.right = f32::NAN;
        title.safe_area.top = f32::INFINITY;
        for (w, h) in [(1920, 1080), (0, 0), (1, 1), (u32::MAX, 1), (1, u32::MAX)] {
            let l = layout(&title, w, h);
            assert!(
                l.lines
                    .iter()
                    .all(|l| l.size.is_finite() && l.x.is_finite())
            );
            if (w, h) == (1920, 1080) {
                assert!(l.safe.contains(&l.ink, 1e-5));
                assert!(l.lines[0].size <= MAX_SIZE);
                assert_eq!(l.lines[1].weight, 900.0);
            }
        }
    }
}
