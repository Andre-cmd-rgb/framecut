//! Text layout: template styles, line breaking within the safe area and block placement.
//!
//! Layout depends only on the frame's aspect ratio, never on its pixel size, so a title is
//! the same picture at 1080p and 4K. Coordinates are in frame heights: (0, 0) is the top-left
//! corner, y grows downwards, and the frame spans `0..aspect` by `0..1`.

use std::collections::HashMap;

use crate::font::{BoundsPen, Face, ShapedGlyph, clamp_weight, optical_size_for};
use crate::spec::{Align, Color, Template, TitleLine, TitleSpec};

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
    /// Left edge of the line's advance box.
    pub x: f32,
    pub baseline: f32,
    /// Advance width, without tracking after the last glyph.
    pub width: f32,
    /// Font size (em), after any shrinking.
    pub size: f32,
    pub weight: f32,
    pub optical_size: f32,
    pub color: Color,
    pub glyphs: Vec<LayoutGlyph>,
}

/// A glyph's pen position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutGlyph {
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
    let role = if index == 0 {
        style.primary
    } else {
        style.secondary
    };
    Resolved {
        weight: clamp_weight(line.weight.map_or(role.weight, f32::from)),
        size: finite_or(line.size, role.size).clamp(0.002, 1.0),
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
/// Lines wrap at spaces to fit the safe area (inside the backing's padding), with line
/// lengths balanced so a wrapped title doesn't end in a lone word. Words never split: if a
/// word or the whole block doesn't fit, all text shrinks uniformly until it does.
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
        let next = scale * attempt.shrink.clamp(0.5, 0.995);
        if next < MIN_SCALE {
            scale = MIN_SCALE;
            attempt = build(spec, aspect, scale, &mut ctx);
            break;
        }
        scale = next;
        attempt = build(spec, aspect, scale, &mut ctx);
    }
    attempt.layout
}

/// Text is never shrunk below this fraction of its specified size.
const MIN_SCALE: f32 = 0.05;

/// Faces and glyph bounds reused across layout attempts.
#[derive(Default)]
struct Context {
    faces: Vec<Face>,
    bounds: HashMap<(usize, u32), Option<[f32; 4]>>,
}

impl Context {
    fn face(&mut self, weight: f32, optical_size: f32) -> usize {
        let found = self
            .faces
            .iter()
            .position(|f| f.weight == weight && f.optical_size == optical_size);
        found.unwrap_or_else(|| {
            self.faces.push(Face::new(weight, optical_size));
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
    face: usize,
    style: Resolved,
    size: f32,
    glyphs: Vec<ShapedGlyph>,
    /// Advance width in em, without trailing tracking.
    width_em: f32,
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
    let align = spec.align.unwrap_or(style.align);
    let backing = spec.backing.as_ref();
    let length = |v: f32| {
        if v.is_finite() {
            v.clamp(0.0, 0.5)
        } else {
            0.0
        }
    };
    let pad_x = backing.map_or(0.0, |b| length(b.padding_x));
    let pad_y = backing.map_or(0.0, |b| length(b.padding_y));
    let avail_w = (safe.width() - 2.0 * pad_x).max(1e-4);

    // Wrap every line.
    let mut rows: Vec<Row> = Vec::new();
    for (index, line) in spec.lines.iter().enumerate() {
        if line.text.trim().is_empty() {
            continue;
        }
        let r = resolve(spec, &style, index, line);
        let size = r.size * scale;
        let face = ctx.face(r.weight, optical_size_for(size));
        let text = if r.uppercase {
            line.text.to_uppercase()
        } else {
            line.text.clone()
        };
        let text = text.replace("\r\n", "\n");
        for paragraph in text.split(['\n', '\r']) {
            let words: Vec<&str> = paragraph
                .split([' ', '\t'])
                .filter(|w| !w.is_empty())
                .collect();
            for range in wrap(&ctx.faces[face], &words, &r, avail_w / size) {
                let text = words[range.0..range.1].join(" ");
                let glyphs = ctx.faces[face].shape(&text, r.tracking, r.uppercase);
                let width_em = run_width(&glyphs, r.tracking);
                rows.push(Row {
                    source: index,
                    text,
                    face,
                    style: r,
                    size,
                    glyphs,
                    width_em,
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
        match align {
            Align::Left => 0.0,
            Align::Center => (block_w - w) * 0.5,
            Align::Right => block_w - w,
        }
    };

    // Ink bounds relative to the block.
    let mut ink = Rect::EMPTY;
    for (row, &baseline) in rows.iter().zip(&baselines) {
        let x0 = row_x(row);
        for g in &row.glyphs {
            if let Some([bx0, by0, bx1, by1]) = ctx.glyph_bounds(row.face, g.id) {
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

    // Place the block in the safe area.
    let cx = |r: &Rect| 0.5 * (r.x0 + r.x1);
    let mut dx = match align {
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
                            .get(&(row.face, g.id))
                            .is_some_and(Option::is_some)
                    })
                    .map(|g| LayoutGlyph {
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

/// Advance width of a shaped run in em, without the tracking after its last glyph.
fn run_width(glyphs: &[ShapedGlyph], tracking: f32) -> f32 {
    if glyphs.is_empty() {
        return 0.0;
    }
    glyphs.iter().map(|g| g.advance).sum::<f32>() - tracking
}

/// Splits `words` into lines no wider than `max_w` em (where possible), as `[start, end)`
/// word ranges. A paragraph without words is one empty line.
fn wrap(face: &Face, words: &[&str], style: &Resolved, max_w: f32) -> Vec<(usize, usize)> {
    if words.len() <= 1 {
        return vec![(0, words.len())];
    }
    // Shape the paragraph once and measure each word and each space from its clusters.
    let joined = words.join(" ");
    let glyphs = face.shape(&joined, style.tracking, style.uppercase);
    let mut starts = Vec::with_capacity(words.len());
    let mut offset = 0usize;
    for w in words {
        starts.push(offset);
        offset += w.len() + 1;
    }
    let mut word_w = vec![0.0f32; words.len()];
    let mut space_w = vec![0.0f32; words.len()];
    for g in &glyphs {
        let cluster = g.cluster as usize;
        let k = starts.partition_point(|&s| s <= cluster) - 1;
        if cluster < starts[k] + words[k].len() {
            word_w[k] += g.advance;
        } else {
            space_w[k] += g.advance;
        }
    }

    let greedy = |max_w: f32| -> Vec<(usize, usize)> {
        let mut lines = Vec::new();
        let mut start = 0;
        let mut width = word_w[0];
        for k in 1..words.len() {
            let candidate = width + space_w[k - 1] + word_w[k];
            if candidate - style.tracking > max_w + 1e-6 {
                lines.push((start, k));
                start = k;
                width = word_w[k];
            } else {
                width = candidate;
            }
        }
        lines.push((start, words.len()));
        lines
    };

    let lines = greedy(max_w);
    if lines.len() < 2 {
        return lines;
    }
    // Balance: the narrowest width that still needs no more lines.
    let widest_word = word_w.iter().fold(0.0f32, |a, &b| a.max(b)) - style.tracking;
    let (mut lo, mut hi) = (widest_word.min(max_w), max_w);
    for _ in 0..24 {
        let mid = 0.5 * (lo + hi);
        if greedy(mid).len() <= lines.len() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    greedy(hi)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{Backing, SafeArea, TitleLine};

    fn spec(template: Template, lines: &[&str]) -> TitleSpec {
        TitleSpec::new(template, lines.iter().copied())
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
    }
}
