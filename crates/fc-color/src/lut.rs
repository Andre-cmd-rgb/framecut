//! `.cube` LUTs (Adobe / Resolve format): parsing, 1D and 3D sampling, and strength.
//!
//! Supported keywords: `TITLE`, `LUT_1D_SIZE`, `LUT_3D_SIZE`, `DOMAIN_MIN`, `DOMAIN_MAX`,
//! and Resolve's `LUT_1D_INPUT_RANGE` / `LUT_3D_INPUT_RANGE`. Lines starting with `#` are
//! comments, as is anything after `#` on a keyword or data line. LF and CRLF line endings,
//! a UTF-8 byte order mark and titles and comments in any encoding are accepted. Unknown
//! keywords are errors rather than silently ignored, so a LUT is never applied with a meaning
//! it did not have.
//!
//! Sampling clamps inputs to the domain. Interpolation is written as
//! `a + f · (b − a)` so that an identity LUT whose lattice step is a power of two
//! (sizes 2, 3, 5, 9, 17, 33, 65, ...) reproduces every input bit for bit.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use thiserror::Error;

/// How to sample between the points of a 3D LUT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Interpolation {
    /// Blend the 8 surrounding lattice points.
    Trilinear,
    /// Blend the 4 points of the enclosing tetrahedron; better on the neutral axis (Resolve
    /// offers it as the higher-quality choice). The GPU shader samples LUTs with hardware
    /// trilinear filtering, so compare GPU output with [`Interpolation::Trilinear`].
    #[default]
    Tetrahedral,
}

/// A per-channel 1D LUT.
#[derive(Debug, Clone, PartialEq)]
pub struct Lut1d {
    title: Option<String>,
    domain: Domain,
    table: Vec<[f64; 3]>,
}

/// A 3D LUT. Entries are stored with red changing fastest, as in `.cube` files.
#[derive(Debug, Clone, PartialEq)]
pub struct Lut3d {
    title: Option<String>,
    domain: Domain,
    size: usize,
    table: Vec<[f64; 3]>,
}

/// Input domain of a LUT, per channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Domain {
    /// Input mapped to the first entry.
    pub min: [f64; 3],
    /// Input mapped to the last entry.
    pub max: [f64; 3],
}

impl Domain {
    /// `[0, 1]` in every channel.
    pub const UNIT: Domain = Domain {
        min: [0.0; 3],
        max: [1.0; 3],
    };

    fn validate(&self) -> Result<(), CubeError> {
        let ok = (0..3).all(|c| {
            self.min[c].is_finite() && self.max[c].is_finite() && self.min[c] < self.max[c]
        });
        if ok {
            Ok(())
        } else {
            Err(CubeError::InvalidDomain)
        }
    }

    /// Lattice cell index and fraction for one channel of a LUT with `n` points per axis.
    fn locate(&self, x: f64, channel: usize, n: usize) -> (usize, f64) {
        let (lo, hi) = (self.min[channel], self.max[channel]);
        let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0) * (n - 1) as f64;
        // The cast saturates and NaN becomes 0, so the index stays in range.
        let i = (t.floor() as usize).min(n - 2);
        (i, t - i as f64)
    }
}

/// Largest accepted sizes (the smallest is 2).
const MAX_1D_SIZE: usize = 65_536;
const MAX_3D_SIZE: usize = 256;

/// Bytes a line may have: a license in one comment is some thousand.
const MAX_LINE: u64 = 1 << 20;

fn lerp(a: [f64; 3], b: [f64; 3], f: f64) -> [f64; 3] {
    [
        a[0] + f * (b[0] - a[0]),
        a[1] + f * (b[1] - a[1]),
        a[2] + f * (b[2] - a[2]),
    ]
}

impl Lut1d {
    /// A 1D LUT from its entries (at least 2) and domain.
    pub fn new(
        table: Vec<[f64; 3]>,
        domain: Domain,
        title: Option<String>,
    ) -> Result<Self, CubeError> {
        if !(2..=MAX_1D_SIZE).contains(&table.len()) {
            return Err(CubeError::InvalidSize(table.len()));
        }
        domain.validate()?;
        Ok(Lut1d {
            title,
            domain,
            table,
        })
    }

    /// The identity over `[0, 1]` with `size` entries.
    pub fn identity(size: usize) -> Result<Self, CubeError> {
        if !(2..=MAX_1D_SIZE).contains(&size) {
            return Err(CubeError::InvalidSize(size));
        }
        let n = (size - 1) as f64;
        let table = (0..size).map(|i| [i as f64 / n; 3]).collect();
        Lut1d::new(table, Domain::UNIT, None)
    }

    /// Number of entries.
    pub fn size(&self) -> usize {
        self.table.len()
    }

    /// The `TITLE`, if any.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The input domain.
    pub fn domain(&self) -> Domain {
        self.domain
    }

    /// The entries.
    pub fn table(&self) -> &[[f64; 3]] {
        &self.table
    }

    /// Applies the LUT to each channel with linear interpolation.
    pub fn apply(&self, rgb: [f64; 3]) -> [f64; 3] {
        let n = self.table.len();
        std::array::from_fn(|c| {
            let (i, f) = self.domain.locate(rgb[c], c, n);
            let (a, b) = (self.table[i][c], self.table[i + 1][c]);
            a + f * (b - a)
        })
    }
}

impl Lut3d {
    /// A 3D LUT from `size³` entries (red fastest) and its domain.
    pub fn new(
        size: usize,
        table: Vec<[f64; 3]>,
        domain: Domain,
        title: Option<String>,
    ) -> Result<Self, CubeError> {
        if !(2..=MAX_3D_SIZE).contains(&size) {
            return Err(CubeError::InvalidSize(size));
        }
        let expected = size * size * size;
        if table.len() != expected {
            return Err(CubeError::WrongEntryCount {
                expected,
                found: table.len(),
            });
        }
        domain.validate()?;
        Ok(Lut3d {
            title,
            domain,
            size,
            table,
        })
    }

    /// A LUT over `[0, 1]³` filled by evaluating `f` at each lattice point.
    pub fn from_fn(size: usize, f: impl Fn([f64; 3]) -> [f64; 3]) -> Result<Self, CubeError> {
        if !(2..=MAX_3D_SIZE).contains(&size) {
            return Err(CubeError::InvalidSize(size));
        }
        let n = (size - 1) as f64;
        let mut table = Vec::with_capacity(size.pow(3));
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    table.push(f([r as f64 / n, g as f64 / n, b as f64 / n]));
                }
            }
        }
        Lut3d::new(size, table, Domain::UNIT, None)
    }

    /// The identity over `[0, 1]³`.
    pub fn identity(size: usize) -> Result<Self, CubeError> {
        Lut3d::from_fn(size, |rgb| rgb)
    }

    /// Points per axis.
    pub fn size(&self) -> usize {
        self.size
    }

    /// The `TITLE`, if any.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// The input domain.
    pub fn domain(&self) -> Domain {
        self.domain
    }

    /// The entries, red fastest.
    pub fn table(&self) -> &[[f64; 3]] {
        &self.table
    }

    /// The entry at lattice indices `(r, g, b)`.
    pub fn at(&self, r: usize, g: usize, b: usize) -> [f64; 3] {
        self.table[r + self.size * (g + self.size * b)]
    }

    /// Samples the LUT.
    pub fn apply(&self, rgb: [f64; 3], interpolation: Interpolation) -> [f64; 3] {
        match interpolation {
            Interpolation::Trilinear => self.sample_trilinear(rgb),
            Interpolation::Tetrahedral => self.sample_tetrahedral(rgb),
        }
    }

    fn cell(&self, rgb: [f64; 3]) -> ([usize; 3], [f64; 3]) {
        let (r, fr) = self.domain.locate(rgb[0], 0, self.size);
        let (g, fg) = self.domain.locate(rgb[1], 1, self.size);
        let (b, fb) = self.domain.locate(rgb[2], 2, self.size);
        ([r, g, b], [fr, fg, fb])
    }

    /// Trilinear interpolation: along red, then green, then blue.
    pub fn sample_trilinear(&self, rgb: [f64; 3]) -> [f64; 3] {
        let ([r, g, b], [fr, fg, fb]) = self.cell(rgb);
        let c = |dr, dg, db| self.at(r + dr, g + dg, b + db);
        let c00 = lerp(c(0, 0, 0), c(1, 0, 0), fr);
        let c10 = lerp(c(0, 1, 0), c(1, 1, 0), fr);
        let c01 = lerp(c(0, 0, 1), c(1, 0, 1), fr);
        let c11 = lerp(c(0, 1, 1), c(1, 1, 1), fr);
        lerp(lerp(c00, c10, fg), lerp(c01, c11, fg), fb)
    }

    /// Tetrahedral interpolation. The cube is split into six tetrahedra along the
    /// black–white diagonal; the fractions' order picks one, and the result walks from the
    /// cell's black corner to its white corner along that tetrahedron's edges.
    pub fn sample_tetrahedral(&self, rgb: [f64; 3]) -> [f64; 3] {
        let ([r, g, b], [fr, fg, fb]) = self.cell(rgb);
        let c = |dr, dg, db| self.at(r + dr, g + dg, b + db);
        let c000 = c(0, 0, 0);
        let c111 = c(1, 1, 1);
        // (first step corner, weight), (second step corner, weight), last weight
        let (p1, w1, p2, w2, w3) = if fr > fg {
            if fg > fb {
                (c(1, 0, 0), fr, c(1, 1, 0), fg, fb)
            } else if fr > fb {
                (c(1, 0, 0), fr, c(1, 0, 1), fb, fg)
            } else {
                (c(0, 0, 1), fb, c(1, 0, 1), fr, fg)
            }
        } else if fb > fg {
            (c(0, 0, 1), fb, c(0, 1, 1), fg, fr)
        } else if fb > fr {
            (c(0, 1, 0), fg, c(0, 1, 1), fb, fr)
        } else {
            (c(0, 1, 0), fg, c(1, 1, 0), fr, fb)
        };
        std::array::from_fn(|k| {
            c000[k] + w1 * (p1[k] - c000[k]) + w2 * (p2[k] - p1[k]) + w3 * (c111[k] - p2[k])
        })
    }
}

/// A parsed `.cube` file.
#[derive(Debug, Clone, PartialEq)]
pub enum CubeLut {
    /// `LUT_1D_SIZE`.
    OneD(Lut1d),
    /// `LUT_3D_SIZE`.
    ThreeD(Lut3d),
}

impl CubeLut {
    /// Reads and parses a `.cube` file, line by line: a file that is something else, a movie
    /// picked by mistake, is refused at its first line instead of being read whole.
    pub fn load(path: &Path) -> Result<Self, CubeError> {
        let io = |source| CubeError::Io {
            path: path.to_path_buf(),
            source,
        };
        CubeLut::read(BufReader::new(File::open(path).map_err(io)?), io)
    }

    fn read(
        mut from: impl BufRead,
        io: impl Fn(std::io::Error) -> CubeError,
    ) -> Result<Self, CubeError> {
        let mut parser = Parser::default();
        let mut line = Vec::new();
        loop {
            line.clear();
            let mut rest = from.by_ref().take(MAX_LINE);
            if rest.read_until(b'\n', &mut line).map_err(&io)? == 0 {
                return parser.finish();
            }
            if rest.limit() == 0 && line.last() != Some(&b'\n') {
                return Err(CubeError::Syntax {
                    line: parser.lines + 1,
                    message: "the line is too long".into(),
                });
            }
            // Titles and comments come in any encoding; everything else is ASCII.
            parser.line(&String::from_utf8_lossy(&line))?;
        }
    }

    /// Parses `.cube` text.
    pub fn parse(text: &str) -> Result<Self, CubeError> {
        let mut parser = Parser::default();
        for line in text.lines() {
            parser.line(line)?;
        }
        parser.finish()
    }

    /// The `TITLE`, if any.
    pub fn title(&self) -> Option<&str> {
        match self {
            CubeLut::OneD(l) => l.title(),
            CubeLut::ThreeD(l) => l.title(),
        }
    }

    /// Applies the LUT. `interpolation` only affects 3D LUTs.
    pub fn apply(&self, rgb: [f64; 3], interpolation: Interpolation) -> [f64; 3] {
        match self {
            CubeLut::OneD(l) => l.apply(rgb),
            CubeLut::ThreeD(l) => l.apply(rgb, interpolation),
        }
    }

    /// Applies the LUT and blends with the input by `strength` (see [`mix`]).
    pub fn apply_with_strength(
        &self,
        rgb: [f64; 3],
        interpolation: Interpolation,
        strength: f64,
    ) -> [f64; 3] {
        mix(rgb, self.apply(rgb, interpolation), strength)
    }
}

/// Blends `original` toward `graded`: `(1 − s) · original + s · graded`, with `s` clamped
/// to `[0, 1]`. Strength 0 returns `original` exactly and 1 returns `graded` exactly. Both
/// inputs must be in the same color space and encoding.
pub fn mix(original: [f64; 3], graded: [f64; 3], strength: f64) -> [f64; 3] {
    let s = strength.clamp(0.0, 1.0);
    std::array::from_fn(|c| (1.0 - s) * original[c] + s * graded[c])
}

/// What the lines of a `.cube` file said so far.
#[derive(Default)]
struct Parser {
    lines: usize,
    title: Option<String>,
    size_1d: Option<usize>,
    size_3d: Option<usize>,
    min: Option<[f64; 3]>,
    max: Option<[f64; 3]>,
    data: Vec<[f64; 3]>,
    surplus: usize,
}

impl Parser {
    fn line(&mut self, line: &str) -> Result<(), CubeError> {
        self.lines += 1;
        let line_no = self.lines;
        let syntax = |message: String| CubeError::Syntax {
            line: line_no,
            message,
        };
        let line = match line_no {
            1 => line.strip_prefix('\u{feff}').unwrap_or(line),
            _ => line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return Ok(());
        }
        let (keyword, rest) = trimmed
            .split_once(char::is_whitespace)
            .map_or((trimmed, ""), |(k, r)| (k, r.trim()));

        // Data lines start with a number.
        if keyword.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '+' | '.')) {
            let values = parse_numbers(strip_comment(trimmed), line_no)?;
            let rgb: [f64; 3] = values
                .try_into()
                .map_err(|v: Vec<f64>| syntax(format!("expected 3 values, found {}", v.len())))?;
            // No keyword may follow the table, so its size is known by now or never. Surplus
            // rows are counted instead of stored: an untrusted file can't make the table grow
            // past what its size line promised.
            let expected = match (self.size_1d, self.size_3d) {
                (Some(n), None) => n,
                (None, Some(n)) => n * n * n,
                (Some(_), Some(_)) => return Err(CubeError::BothSizes),
                (None, None) => return Err(CubeError::MissingSize),
            };
            if self.data.len() >= expected {
                self.surplus += 1;
            } else {
                self.data.push(rgb);
            }
            return Ok(());
        }
        if !self.data.is_empty() {
            return Err(syntax(format!(
                "keyword {:?} after table data",
                shown(keyword)
            )));
        }

        let set_once = |slot: bool| {
            if slot {
                Err(syntax(format!("duplicate {keyword}")))
            } else {
                Ok(())
            }
        };
        match keyword {
            "TITLE" => {
                set_once(self.title.is_some())?;
                self.title = Some(parse_title(rest));
            }
            "LUT_1D_SIZE" | "LUT_3D_SIZE" => {
                let size: usize = strip_comment(rest)
                    .parse()
                    .map_err(|_| syntax(format!("invalid {keyword} {:?}", shown(rest))))?;
                let (slot, max) = if keyword == "LUT_1D_SIZE" {
                    (&mut self.size_1d, MAX_1D_SIZE)
                } else {
                    (&mut self.size_3d, MAX_3D_SIZE)
                };
                set_once(slot.is_some())?;
                if !(2..=max).contains(&size) {
                    return Err(CubeError::InvalidSize(size));
                }
                *slot = Some(size);
                // At once: both input ranges, which follow, would read as one given twice.
                if self.size_1d.is_some() && self.size_3d.is_some() {
                    return Err(CubeError::BothSizes);
                }
            }
            "DOMAIN_MIN" | "DOMAIN_MAX" => {
                let values = parse_numbers(strip_comment(rest), line_no)?;
                let rgb: [f64; 3] = values
                    .try_into()
                    .map_err(|_| syntax(format!("{keyword} needs 3 values")))?;
                let slot = if keyword == "DOMAIN_MIN" {
                    &mut self.min
                } else {
                    &mut self.max
                };
                set_once(slot.is_some())?;
                *slot = Some(rgb);
            }
            "LUT_1D_INPUT_RANGE" | "LUT_3D_INPUT_RANGE" => {
                let values = parse_numbers(strip_comment(rest), line_no)?;
                let [lo, hi]: [f64; 2] = values
                    .try_into()
                    .map_err(|_| syntax(format!("{keyword} needs 2 values")))?;
                set_once(self.min.is_some() || self.max.is_some())?;
                self.min = Some([lo; 3]);
                self.max = Some([hi; 3]);
            }
            other => {
                return Err(syntax(format!("unsupported keyword {:?}", shown(other))));
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<CubeLut, CubeError> {
        let (data, title) = (self.data, self.title);
        if self.surplus > 0 {
            return Err(CubeError::WrongEntryCount {
                expected: data.len(),
                found: data.len() + self.surplus,
            });
        }
        let domain = Domain {
            min: self.min.unwrap_or(Domain::UNIT.min),
            max: self.max.unwrap_or(Domain::UNIT.max),
        };
        match (self.size_1d, self.size_3d) {
            (Some(_), Some(_)) => Err(CubeError::BothSizes),
            (None, None) => Err(CubeError::MissingSize),
            (Some(size), None) => {
                if data.len() != size {
                    return Err(CubeError::WrongEntryCount {
                        expected: size,
                        found: data.len(),
                    });
                }
                Lut1d::new(data, domain, title).map(CubeLut::OneD)
            }
            (None, Some(size)) => Lut3d::new(size, data, domain, title).map(CubeLut::ThreeD),
        }
    }
}

/// As much of `s`, from a file that may be anything, as an error message shows.
fn shown(s: &str) -> &str {
    s.char_indices().nth(40).map_or(s, |(end, _)| &s[..end])
}

fn strip_comment(s: &str) -> &str {
    s.split_once('#').map_or(s, |(before, _)| before).trim()
}

fn parse_title(rest: &str) -> String {
    match rest.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').map_or(quoted, |(t, _)| t).to_owned(),
        None => strip_comment(rest).to_owned(),
    }
}

fn parse_numbers(s: &str, line: usize) -> Result<Vec<f64>, CubeError> {
    s.split_whitespace()
        .map(|token| {
            token
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| CubeError::Syntax {
                    line,
                    message: format!("invalid number {:?}", shown(token)),
                })
        })
        .collect()
}

/// Errors from reading or parsing a `.cube` file.
#[derive(Debug, Error)]
pub enum CubeError {
    /// A line could not be parsed.
    #[error("line {line}: {message}")]
    Syntax {
        /// 1-based line number.
        line: usize,
        /// What is wrong.
        message: String,
    },
    /// Neither `LUT_1D_SIZE` nor `LUT_3D_SIZE` was given.
    #[error("missing LUT_1D_SIZE or LUT_3D_SIZE")]
    MissingSize,
    /// Both sizes were given (a 1D shaper plus 3D LUT), which is not supported.
    #[error("files with both LUT_1D_SIZE and LUT_3D_SIZE are not supported")]
    BothSizes,
    /// The size is outside 2..=65536 (1D) or 2..=256 (3D).
    #[error("unsupported LUT size {0}")]
    InvalidSize(usize),
    /// The number of table rows does not match the size.
    #[error("expected {expected} table entries, found {found}")]
    WrongEntryCount {
        /// Entries the size calls for.
        expected: usize,
        /// Entries present.
        found: usize,
    },
    /// The domain is not finite or min is not below max in every channel.
    #[error("DOMAIN_MIN must be below DOMAIN_MAX in every channel")]
    InvalidDomain,
    /// The file could not be read.
    #[error("{path}: {source}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERPOLATIONS: [Interpolation; 2] =
        [Interpolation::Trilinear, Interpolation::Tetrahedral];

    /// Deterministic pseudo-random points in `[lo, hi]³`.
    fn points(n: usize, lo: f64, hi: f64) -> Vec<[f64; 3]> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            lo + (hi - lo) * (state >> 11) as f64 / (1u64 << 53) as f64
        };
        (0..n).map(|_| [next(), next(), next()]).collect()
    }

    fn assert_close(a: [f64; 3], b: [f64; 3], tol: f64) {
        for i in 0..3 {
            assert!((a[i] - b[i]).abs() <= tol, "{a:?} vs {b:?} (tol {tol:e})");
        }
    }

    #[test]
    fn identity_3d_is_bit_exact() {
        for size in [2, 3, 17, 33, 65] {
            let lut = Lut3d::identity(size).unwrap();
            for interp in INTERPOLATIONS {
                for p in points(2_000, 0.0, 1.0) {
                    assert_eq!(lut.apply(p, interp), p, "size {size} {interp:?}");
                }
                // Lattice points and the corners.
                let n = (size - 1) as f64;
                for i in 0..size {
                    let v = i as f64 / n;
                    assert_eq!(lut.apply([v, 1.0 - v, v], interp), [v, 1.0 - v, v]);
                }
            }
        }
    }

    #[test]
    fn identity_with_non_power_of_two_step_is_within_rounding() {
        let lut = Lut3d::identity(50).unwrap();
        for interp in INTERPOLATIONS {
            for p in points(2_000, 0.0, 1.0) {
                assert_close(lut.apply(p, interp), p, 4.0 * f64::EPSILON);
            }
        }
    }

    #[test]
    fn identity_1d_is_bit_exact() {
        let lut = Lut1d::identity(1024 + 1).unwrap();
        for p in points(2_000, 0.0, 1.0) {
            assert_eq!(lut.apply(p), p);
        }
    }

    #[test]
    fn both_interpolations_reproduce_affine_maps() {
        // Any affine map is reproduced exactly (up to rounding) by both methods, so this
        // checks the corner weights of every tetrahedron.
        let f = |[r, g, b]: [f64; 3]| {
            [
                0.2 + 0.5 * r - 0.1 * g + 0.3 * b,
                -0.1 + 0.2 * r + 0.9 * g,
                0.7 * b - 0.2 * r + 0.05,
            ]
        };
        let lut = Lut3d::from_fn(7, f).unwrap();
        for interp in INTERPOLATIONS {
            for p in points(5_000, 0.0, 1.0) {
                assert_close(lut.apply(p, interp), f(p), 1e-14);
            }
        }
    }

    #[test]
    fn tetrahedral_follows_the_neutral_axis() {
        // A LUT that is only non-linear in a single corner: on the grey axis tetrahedral
        // sees just the diagonal endpoints, while trilinear mixes in the off-axis corner.
        let lut = Lut3d::from_fn(2, |p| if p == [1.0, 0.0, 0.0] { [9.0; 3] } else { p }).unwrap();
        let grey = [0.25; 3];
        assert_eq!(lut.sample_tetrahedral(grey), grey);
        assert_ne!(lut.sample_trilinear(grey), grey);
    }

    #[test]
    fn inputs_clamp_to_the_domain() {
        let lut = Lut3d::from_fn(5, |[r, g, b]| [r * 0.5, g * 0.5, b * 0.5]).unwrap();
        for interp in INTERPOLATIONS {
            assert_eq!(lut.apply([-1.0, 2.0, 0.5], interp), [0.0, 0.5, 0.25]);
        }
        let nan = lut.apply([f64::NAN, 0.5, 0.5], Interpolation::Tetrahedral);
        assert!(nan[0].is_nan());
    }

    #[test]
    fn strength_mixes_exactly_at_the_ends() {
        let cube = CubeLut::ThreeD(Lut3d::from_fn(9, |[r, g, b]| [g, b, r * r]).unwrap());
        let p = [0.3, 0.6, 0.9];
        let full = cube.apply(p, Interpolation::Tetrahedral);
        assert_eq!(
            cube.apply_with_strength(p, Interpolation::Tetrahedral, 0.0),
            p
        );
        assert_eq!(
            cube.apply_with_strength(p, Interpolation::Tetrahedral, 1.0),
            full
        );
        assert_eq!(
            cube.apply_with_strength(p, Interpolation::Tetrahedral, 7.0),
            full
        );
        let half = cube.apply_with_strength(p, Interpolation::Tetrahedral, 0.5);
        assert_close(half, std::array::from_fn(|c| (p[c] + full[c]) / 2.0), 1e-15);
    }

    #[test]
    fn parses_3d_with_comments_title_and_crlf() {
        let text = "\u{feff}# Created by hand\r\nTITLE \"Swap # test\"\r\n\r\nLUT_3D_SIZE 2 # two points\r\n\
                    DOMAIN_MIN 0 0 0\r\nDOMAIN_MAX 1 1 1\r\n\
                    0 0 0\r\n1 0 0\r\n0 1 0\r\n1 1 0\r\n# mid-table comment\r\n\
                    0 0 1\r\n1 0 1\r\n0 1 1\r\n1.0 1.0 1.0 # white\r\n";
        let CubeLut::ThreeD(lut) = CubeLut::parse(text).unwrap() else {
            panic!("expected 3D");
        };
        assert_eq!(lut.title(), Some("Swap # test"));
        assert_eq!(lut.size(), 2);
        assert_eq!(
            lut,
            Lut3d {
                title: Some("Swap # test".into()),
                ..Lut3d::identity(2).unwrap()
            }
        );
        assert_eq!(lut.at(1, 0, 0), [1.0, 0.0, 0.0]);
        assert_eq!(lut.at(0, 0, 1), [0.0, 0.0, 1.0]);
    }

    #[test]
    fn parses_1d_with_domain() {
        let text = "LUT_1D_SIZE 3\nDOMAIN_MIN 0 0 0\nDOMAIN_MAX 2 2 2\n0 0 0\n0.25 0.5 1\n1 1 1\n";
        let lut = CubeLut::parse(text).unwrap();
        let CubeLut::OneD(one) = &lut else {
            panic!("expected 1D");
        };
        assert_eq!(one.domain().max, [2.0; 3]);
        assert_eq!(
            lut.apply([1.0, 1.0, 1.0], Interpolation::Trilinear),
            [0.25, 0.5, 1.0]
        );
        assert_eq!(
            lut.apply([0.5, 3.0, -1.0], Interpolation::Trilinear),
            [0.125, 1.0, 0.0]
        );
        assert_eq!(lut.title(), None);

        let resolve = "LUT_1D_SIZE 2\nLUT_1D_INPUT_RANGE -0.5 1.5\n0 0 0\n1 1 1\n";
        let CubeLut::OneD(one) = CubeLut::parse(resolve).unwrap() else {
            panic!("expected 1D");
        };
        assert_eq!(one.domain().min, [-0.5; 3]);
        assert_eq!(one.apply([0.5; 3]), [0.5; 3]);
    }

    #[test]
    fn rejects_malformed_files() {
        let err = |text: &str| CubeLut::parse(text).unwrap_err();
        assert!(matches!(err("0 0 0\n"), CubeError::MissingSize));
        assert!(matches!(
            err("LUT_1D_SIZE 2\nLUT_3D_SIZE 2\n"),
            CubeError::BothSizes
        ));
        // As Resolve writes a shaper with a 3D LUT.
        assert!(matches!(
            err(
                "LUT_1D_SIZE 2\nLUT_1D_INPUT_RANGE 0 1\nLUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0 1\n\
                 0 0 0\n1 1 1\n"
            ),
            CubeError::BothSizes
        ));
        assert!(matches!(
            err("LUT_3D_SIZE 1\n0 0 0\n"),
            CubeError::InvalidSize(1)
        ));
        assert!(matches!(
            err("LUT_3D_SIZE 2\n0 0 0\n"),
            CubeError::WrongEntryCount {
                expected: 8,
                found: 1
            }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\n0 0 0\n1 1\n"),
            CubeError::Syntax { line: 3, .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\n0 0 0\n1 x 1\n"),
            CubeError::Syntax { line: 3, .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\n0 0 nan\n1 1 1\n"),
            CubeError::Syntax { .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\nLUT_IN_VIDEO_RANGE\n0 0 0\n1 1 1\n"),
            CubeError::Syntax { line: 2, .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\n0 0 0\nDOMAIN_MAX 1 1 1\n1 1 1\n"),
            CubeError::Syntax { line: 3, .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\nDOMAIN_MIN 1 0 0\n0 0 0\n1 1 1\n"),
            CubeError::InvalidDomain
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\nLUT_1D_SIZE 2\n0 0 0\n1 1 1\n"),
            CubeError::Syntax { line: 2, .. }
        ));
        // Surplus rows are counted, not stored.
        assert!(matches!(
            err("LUT_1D_SIZE 2\n0 0 0\n1 1 1\n1 1 1\n1 1 1\n"),
            CubeError::WrongEntryCount {
                expected: 2,
                found: 4
            }
        ));
        // Sizes are checked on their own line, before any table is collected.
        assert!(matches!(
            err("LUT_3D_SIZE 100000\n0 0 0\n"),
            CubeError::InvalidSize(100_000)
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 18446744073709551616\n"),
            CubeError::Syntax { line: 1, .. }
        ));
        assert!(matches!(
            err("LUT_1D_SIZE 2\nLUT_1D_INPUT_RANGE 1 0\n0 0 0\n1 1 1\n"),
            CubeError::InvalidDomain
        ));
    }

    /// The file dialog offers every file, and projects name any: a movie is refused for what
    /// it starts with, not read into memory first.
    #[test]
    fn files_that_are_no_lut_are_not_read_whole() {
        /// Repeats its bytes for ever; panics once far more was asked for than needed.
        struct Endless(&'static [u8], usize);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert!(self.1 < 4 << 20, "still reading");
                for b in buf.iter_mut() {
                    *b = self.0[self.1 % self.0.len()];
                    self.1 += 1;
                }
                Ok(buf.len())
            }
        }
        let io = |source| CubeError::Io {
            path: PathBuf::new(),
            source,
        };
        for bytes in [
            &b"\0\0\0\x14ftypqt  \xff\xd8"[..],
            b"\0\0\0\x14ftypqt  \n\xff\xd8",
            b"0.1 0.2 0.3\n",
            b"\0",
            b"0\0\0\0",
            b"-----",
        ] {
            let e = CubeLut::read(BufReader::new(Endless(bytes, 0)), io).unwrap_err();
            assert!(
                matches!(
                    e,
                    CubeError::Syntax { line: 1, .. } | CubeError::MissingSize
                ),
                "{e}"
            );
            assert!(e.to_string().len() < 200, "{e}");
        }
    }

    /// Resolve, Adobe and others order and space their files differently.
    #[test]
    fn reads_files_as_other_programs_write_them() {
        for (head, eol, title) in [
            (
                "TITLE \"Generated by Resolve\"\nLUT_3D_SIZE 2\nLUT_3D_INPUT_RANGE 0.0 1.0\n\n",
                "\n",
                Some("Generated by Resolve"),
            ),
            (
                "\u{feff}#Created by: Adobe\r\n#Copyright: \r\nTITLE \"Film\"\r\n\r\n#LUT size\r\n\
                 LUT_3D_SIZE 2\r\n\r\n#data domain\r\nDOMAIN_MIN 0.0 0.0 0.0\r\n\
                 DOMAIN_MAX 1.0 1.0 1.0\r\n\r\n#LUT data points\r\n",
                "\r\n",
                Some("Film"),
            ),
            (
                "\n \t\nLUT_3D_SIZE\t2\nTITLE\tFilm look\n",
                " \n",
                Some("Film look"),
            ),
            (
                &format!("#{}\nLUT_3D_SIZE  2 \n", "x".repeat(100_000)),
                "\n",
                None,
            ),
        ] {
            for sep in [" ", "\t", "   "] {
                let mut text = String::from(head);
                for i in 0..8u8 {
                    let [r, g, b] = [0, 1, 2].map(|bit| f64::from(i >> bit & 1));
                    text += &format!("{r:.6e}{sep}{g:.6}{sep}{b:E}{eol}");
                }
                let read = CubeLut::read(text.as_bytes(), |e| panic!("{e}")).unwrap();
                assert_eq!(read, CubeLut::parse(&text).unwrap());
                assert_eq!(read.title(), title);
                let CubeLut::ThreeD(lut) = read else {
                    panic!("expected 3D");
                };
                assert_eq!(lut.table(), Lut3d::identity(2).unwrap().table());
                assert_eq!(lut.domain(), Domain::UNIT);
            }
        }
    }

    /// The export shows these messages.
    #[test]
    fn errors_show_only_the_start_of_what_is_wrong() {
        let long = "9\u{1}é".repeat(10_000);
        for text in [
            long.clone(),
            format!("x{long}"),
            format!("LUT_3D_SIZE {long}"),
            format!("DOMAIN_MIN 0 0 {long}"),
            format!("LUT_1D_SIZE 2\n0 0 {long}"),
            format!("LUT_1D_SIZE 2\n0 0 0\nx{long}"),
        ] {
            let e = CubeLut::parse(&text).unwrap_err();
            let line = text.lines().count();
            assert!(
                matches!(e, CubeError::Syntax { line: l, .. } if l == line),
                "{e}"
            );
            assert!(e.to_string().len() < 300, "{e}");
        }
    }

    #[test]
    fn titles_and_comments_come_in_any_encoding() {
        // "Café" and a copyright sign as Windows writes them in Western Europe.
        let file = b"TITLE \"Caf\xe9\"\r\n# \xa9 2026\r\nLUT_1D_SIZE 2\r\n0 0 0\r\n1 1 1";
        let lut = CubeLut::read(&file[..], |e| panic!("{e}")).unwrap();
        assert_eq!(lut.title(), Some("Caf\u{fffd}"));
        assert!(matches!(lut, CubeLut::OneD(l) if l.size() == 2));
        // Numbers don't.
        let e = CubeLut::read(&b"LUT_1D_SIZE 2\n0 0 \xb2\n1 1 1\n"[..], |e| panic!("{e}"));
        assert!(matches!(e, Err(CubeError::Syntax { line: 2, .. })));
    }

    #[test]
    fn domains_apply_per_channel() {
        let lut = Lut3d::new(
            2,
            Lut3d::identity(2).unwrap().table().to_vec(),
            Domain {
                min: [0.0, -1.0, 0.5],
                max: [1.0, 1.0, 1.5],
            },
            None,
        )
        .unwrap();
        for interp in INTERPOLATIONS {
            assert_close(lut.apply([0.25, 0.0, 1.0], interp), [0.25, 0.5, 0.5], 1e-15);
            assert_close(lut.apply([2.0, -3.0, 0.0], interp), [1.0, 0.0, 0.0], 1e-15);
        }
    }
}
