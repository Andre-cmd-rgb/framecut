//! A small 3×3 matrix type for color conversions.

use std::ops::Mul;

/// A 3×3 matrix of `f64`, stored row-major: `m.0[row][col]`.
///
/// [`Mat3::apply`] computes `out[row] = Σ m[row][col] · in[col]`. WGSL's `mat3x3` is
/// column-major, so upload [`Mat3::transpose`] (or the columns) when mirroring this in a shader.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mat3(pub [[f64; 3]; 3]);

impl Mat3 {
    /// The identity matrix.
    pub const IDENTITY: Mat3 = Mat3([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]);

    /// Builds a matrix from its rows.
    pub const fn from_rows(rows: [[f64; 3]; 3]) -> Self {
        Mat3(rows)
    }

    /// Builds a matrix from its columns.
    pub const fn from_columns(c: [[f64; 3]; 3]) -> Self {
        Mat3([
            [c[0][0], c[1][0], c[2][0]],
            [c[0][1], c[1][1], c[2][1]],
            [c[0][2], c[1][2], c[2][2]],
        ])
    }

    /// A diagonal matrix (per-channel gains).
    pub const fn diagonal(d: [f64; 3]) -> Self {
        Mat3([[d[0], 0.0, 0.0], [0.0, d[1], 0.0], [0.0, 0.0, d[2]]])
    }

    /// The rows of the matrix.
    pub const fn rows(&self) -> [[f64; 3]; 3] {
        self.0
    }

    /// The transposed matrix.
    pub const fn transpose(&self) -> Self {
        Mat3::from_columns(self.0)
    }

    /// Multiplies the matrix by a column vector.
    pub fn apply(&self, v: [f64; 3]) -> [f64; 3] {
        let m = &self.0;
        [
            m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
            m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
            m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
        ]
    }

    /// The determinant.
    pub fn determinant(&self) -> f64 {
        let m = &self.0;
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    }

    /// The inverse, or `None` if the matrix is singular or not finite.
    pub fn inverse(&self) -> Option<Mat3> {
        let m = &self.0;
        let det = self.determinant();
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let cofactor = |r0: usize, r1: usize, c0: usize, c1: usize| {
            m[r0][c0] * m[r1][c1] - m[r0][c1] * m[r1][c0]
        };
        // Adjugate (transposed cofactor matrix) divided by the determinant.
        let adj = [
            [
                cofactor(1, 2, 1, 2),
                -cofactor(0, 2, 1, 2),
                cofactor(0, 1, 1, 2),
            ],
            [
                -cofactor(1, 2, 0, 2),
                cofactor(0, 2, 0, 2),
                -cofactor(0, 1, 0, 2),
            ],
            [
                cofactor(1, 2, 0, 1),
                -cofactor(0, 2, 0, 1),
                cofactor(0, 1, 0, 1),
            ],
        ];
        let mut out = [[0.0; 3]; 3];
        for (row, adj_row) in out.iter_mut().zip(adj) {
            for (value, a) in row.iter_mut().zip(adj_row) {
                *value = a / det;
            }
        }
        let inv = Mat3(out);
        inv.0.iter().flatten().all(|v| v.is_finite()).then_some(inv)
    }

    /// The largest absolute difference between corresponding entries.
    pub fn max_abs_diff(&self, other: &Mat3) -> f64 {
        self.0
            .iter()
            .flatten()
            .zip(other.0.iter().flatten())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max)
    }
}

impl Mul for Mat3 {
    type Output = Mat3;

    /// Matrix product `self · rhs`: applying the result equals applying `rhs`, then `self`.
    fn mul(self, rhs: Mat3) -> Mat3 {
        let mut out = [[0.0; 3]; 3];
        for (r, row) in out.iter_mut().enumerate() {
            for (c, value) in row.iter_mut().enumerate() {
                *value = (0..3).map(|k| self.0[r][k] * rhs.0[k][c]).sum();
            }
        }
        Mat3(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_round_trips() {
        let m = Mat3([[2.0, 1.0, 0.5], [0.25, 3.0, -1.0], [0.0, 0.75, 1.5]]);
        let inv = m.inverse().expect("invertible");
        assert!((m * inv).max_abs_diff(&Mat3::IDENTITY) < 1e-15);
        assert!((inv * m).max_abs_diff(&Mat3::IDENTITY) < 1e-15);
    }

    #[test]
    fn singular_has_no_inverse() {
        let m = Mat3([[1.0, 2.0, 3.0], [2.0, 4.0, 6.0], [0.0, 1.0, 1.0]]);
        assert_eq!(m.inverse(), None);
    }

    #[test]
    fn product_order_matches_apply_order() {
        let a = Mat3([[1.0, 2.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 3.0]]);
        let b = Mat3::diagonal([2.0, 3.0, 4.0]);
        let v = [1.0, -2.0, 0.5];
        assert_eq!((a * b).apply(v), a.apply(b.apply(v)));
        assert_eq!(Mat3::from_columns(a.transpose().rows()), a);
    }
}
