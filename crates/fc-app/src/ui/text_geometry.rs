//! Where the characters of one shaped line are: the caret, the selection and the pointer of a
//! text field, also in Arabic and Hebrew and in lines that mix directions.
//!
//! GPUI's own lookups assume the glyphs run left to right in the order of the text.

use std::ops::Range;

use gpui::ShapedLine;
use unicode_bidi::{BidiClass, bidi_class};
use unicode_segmentation::UnicodeSegmentation;

/// The direction `c` has by itself; digits run left to right, spaces and punctuation follow
/// their neighbors.
fn direction(c: char) -> Option<Direction> {
    match bidi_class(c) {
        BidiClass::R | BidiClass::AL => Some(Direction::RightToLeft),
        BidiClass::L | BidiClass::EN | BidiClass::AN => Some(Direction::LeftToRight),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    LeftToRight,
    RightToLeft,
}

/// Whether a line of `text` starts on the right: its first letter reads right to left.
pub fn reads_right_to_left(text: &str) -> bool {
    text.chars()
        .find_map(|c| match bidi_class(c) {
            BidiClass::R | BidiClass::AL => Some(true),
            BidiClass::L => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

/// Characters drawn as one: usually a letter with its marks, or a ligature.
#[derive(Debug, Clone, PartialEq)]
struct Cluster {
    /// Its bytes in the line's text.
    range: Range<usize>,
    x0: f32,
    x1: f32,
    right_to_left: bool,
    /// Byte offsets inside the text where the caret can stand: the start of each character
    /// as the reader sees it, and the end.
    stops: Vec<usize>,
}

impl Cluster {
    /// The x of stop `i`.
    fn x_of_stop(&self, i: usize) -> f32 {
        let share = i as f32 / (self.stops.len() - 1).max(1) as f32;
        if self.right_to_left {
            self.x1 - (self.x1 - self.x0) * share
        } else {
            self.x0 + (self.x1 - self.x0) * share
        }
    }

    fn x_of(&self, offset: usize) -> f32 {
        let i = self.stops.partition_point(|s| *s < offset);
        self.x_of_stop(i.min(self.stops.len() - 1))
    }
}

/// The clusters of one line, left to right as drawn.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LineGeometry {
    clusters: Vec<Cluster>,
    len: usize,
    pub width: f32,
    /// The line starts on the right.
    pub right_to_left: bool,
}

impl LineGeometry {
    pub fn of(line: &ShapedLine) -> LineGeometry {
        let glyphs: Vec<(usize, f32)> = line
            .runs
            .iter()
            .flat_map(|r| r.glyphs.iter())
            .map(|g| (g.index, f32::from(g.position.x)))
            .collect();
        LineGeometry::new(&line.text, &glyphs, f32::from(line.width))
    }

    /// `glyphs` are the byte each glyph starts at and its left edge, left to right as drawn.
    fn new(text: &str, glyphs: &[(usize, f32)], width: f32) -> LineGeometry {
        let mut starts: Vec<usize> = glyphs.iter().map(|g| g.0).collect();
        starts.sort_unstable();
        starts.dedup();
        let mut clusters: Vec<Cluster> = Vec::new();
        for &(index, x) in glyphs {
            // Marks are glyphs of their own on the same letter.
            if let Some(last) = clusters.last_mut().filter(|c| c.range.start == index) {
                last.x0 = last.x0.min(x);
                continue;
            }
            let next = starts.partition_point(|s| *s <= index);
            // Whatever comes before the first glyph's text (nothing drawn for it) goes with it.
            let start = if next == 1 { 0 } else { index };
            let end = starts.get(next).copied().unwrap_or(text.len());
            let Some(part) = text.get(start..end) else {
                continue;
            };
            let mut stops: Vec<usize> = part
                .grapheme_indices(true)
                .map(|(i, _)| start + i)
                .collect();
            stops.push(end);
            clusters.push(Cluster {
                range: start..end,
                x0: x,
                x1: width,
                right_to_left: false,
                stops,
            });
        }
        for i in 1..clusters.len() {
            clusters[i - 1].x1 = clusters[i].x0.max(clusters[i - 1].x0);
        }
        let line_rtl = reads_right_to_left(text);
        let own = |c: &Cluster| text[c.range.clone()].chars().find_map(direction);
        for i in 0..clusters.len() {
            // Spaces between two words of one direction are part of it; others follow the line.
            let before = clusters[..i].iter().rev().find_map(own);
            let after = clusters[i + 1..].iter().find_map(own);
            let line = if line_rtl {
                Direction::RightToLeft
            } else {
                Direction::LeftToRight
            };
            let d = own(&clusters[i]).unwrap_or(match (before, after) {
                (Some(a), Some(b)) if a == b => a,
                _ => line,
            });
            clusters[i].right_to_left = d == Direction::RightToLeft;
        }
        LineGeometry {
            clusters,
            len: text.len(),
            width,
            right_to_left: line_rtl,
        }
    }

    /// The caret's x before the character at `offset`, or after the last one.
    pub fn caret(&self, offset: usize) -> f32 {
        if let Some(c) = self.clusters.iter().find(|c| c.range.contains(&offset)) {
            return c.x_of(offset);
        }
        match self.clusters.iter().find(|c| c.range.end == self.len) {
            Some(last) => last.x_of(self.len),
            None => 0.0,
        }
    }

    /// The parts of the line covered by `range`, left to right. Text of both directions can
    /// be in several parts.
    pub fn spans(&self, range: &Range<usize>) -> Vec<(f32, f32)> {
        let mut out: Vec<(f32, f32)> = Vec::new();
        for c in &self.clusters {
            let (a, b) = (range.start.max(c.range.start), range.end.min(c.range.end));
            if a >= b {
                continue;
            }
            let (xa, xb) = (c.x_of(a), c.x_of(b));
            let (x0, x1) = (xa.min(xb), xa.max(xb));
            match out.last_mut() {
                Some(last) if (last.1 - x0).abs() < 0.5 => last.1 = x1,
                _ => out.push((x0, x1)),
            }
        }
        out
    }

    /// The caret position nearest to `x`.
    pub fn offset_at(&self, x: f32) -> usize {
        let Some(c) = self
            .clusters
            .iter()
            .find(|c| x < c.x1)
            .or(self.clusters.last())
        else {
            return 0;
        };
        (0..c.stops.len())
            .min_by(|a, b| {
                let d = |i: usize| (c.x_of_stop(i) - x).abs();
                d(*a).total_cmp(&d(*b))
            })
            .map_or(c.range.start, |i| c.stops[i])
    }
}

/// Where a line `width` wide starts in a field `field` wide: at its own side while it fits.
/// A longer one moves from where it was (`previous`) only as far as it takes to show the
/// caret; without the caret it shows its beginning.
pub fn line_origin(
    previous: f32,
    width: f32,
    field: f32,
    caret: Option<f32>,
    right_to_left: bool,
) -> f32 {
    let start = if right_to_left { field - width } else { 0.0 };
    // The caret is a pixel wide, also after the last character.
    if width < field {
        return start;
    }
    let Some(caret) = caret else {
        return start;
    };
    let origin = previous.clamp(field - width - 1.0, 0.0);
    if caret + origin < 0.0 {
        -caret
    } else if caret + origin > field - 1.0 {
        field - 1.0 - caret
    } else {
        origin
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Glyphs 10 px wide, one per entry of `order` (byte offsets as drawn, left to right).
    fn line(text: &str, order: &[usize]) -> LineGeometry {
        let glyphs: Vec<(usize, f32)> = order
            .iter()
            .enumerate()
            .map(|(i, at)| (*at, i as f32 * 10.0))
            .collect();
        LineGeometry::new(text, &glyphs, order.len() as f32 * 10.0)
    }

    #[test]
    fn latin_reads_as_before() {
        let g = line("abc", &[0, 1, 2]);
        assert!(!g.right_to_left);
        assert_eq!([0, 1, 3].map(|o| g.caret(o)), [0.0, 10.0, 30.0]);
        assert_eq!(g.spans(&(1..3)), [(10.0, 30.0)]);
        assert_eq!([-5.0, 4.0, 6.0, 99.0].map(|x| g.offset_at(x)), [0, 0, 1, 3]);
    }

    /// Arabic starts at the right: the caret before the first letter is at the line's right
    /// edge, and after the last one at the left.
    #[test]
    fn arabic_runs_from_the_right() {
        // Three letters of two bytes, drawn last to first.
        let g = line("فاس", &[4, 2, 0]);
        assert!(g.right_to_left);
        assert_eq!([0, 2, 4, 6].map(|o| g.caret(o)), [30.0, 20.0, 10.0, 0.0]);
        assert_eq!(g.spans(&(0..2)), [(20.0, 30.0)]);
        assert_eq!(g.spans(&(0..6)), [(0.0, 30.0)]);
        assert_eq!([29.0, 21.0, 1.0].map(|x| g.offset_at(x)), [0, 2, 6]);
    }

    /// One selection across both directions covers two separate parts.
    #[test]
    fn mixed_lines_select_in_parts() {
        // "ab" then two Arabic letters: drawn a, b, second letter, first letter.
        let g = line("abفا", &[0, 1, 4, 2]);
        assert!(!g.right_to_left);
        assert_eq!(g.spans(&(1..4)), [(10.0, 20.0), (30.0, 40.0)]);
        assert_eq!(g.caret(2), 40.0, "before the first Arabic letter");
        assert_eq!(g.caret(6), 20.0, "after the last one");
        // A space between Arabic words belongs to them.
        let g = line("ف ا", &[3, 2, 0]);
        assert_eq!(g.caret(2), 20.0);
        assert_eq!(g.caret(3), 10.0);
    }

    /// Letters drawn as one still have a place for the caret between them, and a mark never
    /// gets one of its own.
    #[test]
    fn ligatures_split_and_marks_do_not() {
        // Lam and alef in one glyph.
        let g = line("لا", &[0]);
        assert_eq!([0, 2, 4].map(|o| g.caret(o)), [10.0, 5.0, 0.0]);
        // Beh with a fatha, in two glyphs of one cluster.
        let text = "ب\u{64e}";
        let g = LineGeometry::new(text, &[(0, 0.0), (0, 3.0)], 10.0);
        assert_eq!(g.offset_at(5.1), 0);
        assert_eq!(g.offset_at(4.9), text.len());
    }

    #[test]
    fn empty_and_odd_lines() {
        let g = line("", &[]);
        assert_eq!((g.caret(0), g.offset_at(40.0)), (0.0, 0));
        assert!(g.spans(&(0..0)).is_empty());
        // A glyph that claims to start past the text is left out.
        let g = LineGeometry::new("a", &[(0, 0.0), (9, 10.0)], 20.0);
        assert_eq!(g.caret(1), 0.0_f32.max(g.caret(1)));
    }

    #[test]
    fn a_long_line_follows_the_caret() {
        // It fits: at its own side.
        assert_eq!(line_origin(-30.0, 80.0, 100.0, Some(80.0), false), 0.0);
        assert_eq!(line_origin(0.0, 80.0, 100.0, Some(0.0), true), 20.0);
        // Typing at the end keeps the caret at the right edge; moving inside what shows
        // leaves the text where it is; going home shows the start.
        let end = line_origin(0.0, 150.0, 100.0, Some(150.0), false);
        assert_eq!(end, -51.0);
        assert_eq!(line_origin(end, 150.0, 100.0, Some(80.0), false), end);
        assert_eq!(line_origin(end, 150.0, 100.0, Some(0.0), false), 0.0);
        // Without the keyboard it shows its beginning.
        assert_eq!(line_origin(end, 150.0, 100.0, None, false), 0.0);
        assert_eq!(line_origin(0.0, 150.0, 100.0, None, true), -50.0);
    }
}
