//! Which textures a decoded frame needs and how to read code values from them.

use fc_media::{ChromaSubsampling, PixelLayout};

/// Texture format of one plane, as the shader samples it (normalized unsigned).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlaneFormat {
    R8,
    Rg8,
    R16,
    Rg16,
}

impl PlaneFormat {
    pub fn bytes_per_texel(self) -> u32 {
        match self {
            PlaneFormat::R8 => 1,
            PlaneFormat::Rg8 | PlaneFormat::R16 => 2,
            PlaneFormat::Rg16 => 4,
        }
    }
}

/// How a pixel layout maps to shader planes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaneSetup {
    /// 2 for semi-planar (Y + interleaved CbCr), 3 for planar.
    pub planes: u8,
    pub formats: [PlaneFormat; 3],
    /// Chroma subsampling divisors (2, 2) for 4:2:0, (2, 1) for 4:2:2, (1, 1) for 4:4:4.
    pub chroma_div: (u32, u32),
    /// Multiplier from a normalized sample to a code value. P010 stores 10 bits in the high
    /// bits of 16 (`65535 / 64`); planar 10-bit stores them in the low bits (`65535`).
    pub code_scale: f32,
    pub bit_depth: u8,
}

impl PlaneSetup {
    /// The setup for a decoded frame's layout, or `None` for layouts the shader can't read
    /// yet: RGB, alpha, packed 4:2:2, big-endian, Cr-first semi-planar (`nv21`, `nv42`)
    /// and semi-planar formats this table does not know.
    ///
    /// Semi-planar formats are recognized by FFmpeg name (FFmpeg flags them as planar too):
    /// the `p0xx`/`p2xx`/`p4xx` family stores codes in the high bits of 16 (MSB-aligned),
    /// `nv20le` in the low bits. Planar formats wider than 8 bits store codes in the low bits.
    pub fn for_layout(layout: &PixelLayout) -> Option<PlaneSetup> {
        let chroma_div = match layout.chroma {
            ChromaSubsampling::Cs420 => (2, 2),
            ChromaSubsampling::Cs422 => (2, 1),
            ChromaSubsampling::Cs444 => (1, 1),
            ChromaSubsampling::None => return None,
        };
        if layout.alpha {
            return None;
        }
        let depth = layout.bit_depth;
        if !(8..=16).contains(&depth) {
            return None;
        }
        let name = layout.format.as_str();
        enum Kind {
            Planar,
            SemiPlanar { msb_aligned: bool },
        }
        let kind = match name {
            "nv12" | "nv16" | "nv24" | "p010le" | "p012le" | "p016le" | "p210le" | "p212le"
            | "p216le" | "p410le" | "p412le" | "p416le" => Kind::SemiPlanar { msb_aligned: true },
            "nv20le" => Kind::SemiPlanar { msb_aligned: false },
            // Cr before Cb, big-endian, or another interleaved layout the shader doesn't read.
            _ if name.starts_with("nv") || (name.starts_with('p') && name.ends_with("be")) => {
                return None;
            }
            _ if layout.planar && (depth == 8 || name.ends_with("le")) => Kind::Planar,
            _ => return None,
        };
        let wide = depth > 8;
        let (single, pair) = if wide {
            (PlaneFormat::R16, PlaneFormat::Rg16)
        } else {
            (PlaneFormat::R8, PlaneFormat::Rg8)
        };
        let code_scale = match kind {
            _ if !wide => 255.0,
            // The code sits in the top `depth` bits of 16.
            Kind::SemiPlanar { msb_aligned: true } => 65535.0 / f32::powi(2.0, 16 - depth as i32),
            Kind::SemiPlanar { msb_aligned: false } | Kind::Planar => 65535.0,
        };
        let (planes, formats) = match kind {
            Kind::SemiPlanar { .. } => (2, [single, pair, pair]),
            Kind::Planar => (3, [single; 3]),
        };
        Some(PlaneSetup {
            planes,
            formats,
            chroma_div,
            code_scale,
            bit_depth: depth,
        })
    }

    /// Size of plane `index` for a picture of `width` x `height`.
    pub fn plane_size(&self, index: usize, width: u32, height: u32) -> (u32, u32) {
        if index == 0 {
            (width, height)
        } else {
            (
                width.div_ceil(self.chroma_div.0),
                height.div_ceil(self.chroma_div.1),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(format: &str, depth: u8, chroma: ChromaSubsampling, planar: bool) -> PixelLayout {
        PixelLayout {
            format: format.into(),
            bit_depth: depth,
            chroma,
            planar,
            alpha: false,
        }
    }

    #[test]
    fn hardware_p010() {
        let s =
            PlaneSetup::for_layout(&layout("p010le", 10, ChromaSubsampling::Cs420, true)).unwrap();
        assert_eq!(s.planes, 2);
        assert_eq!(s.formats[1], PlaneFormat::Rg16);
        // Code 940 stored as 940 << 6 reads back as 940.
        let sample = (940u32 << 6) as f32 / 65535.0;
        assert!((sample * s.code_scale - 940.0).abs() < 1e-3);
    }

    #[test]
    fn software_422_10bit() {
        let s = PlaneSetup::for_layout(&layout("yuv422p10le", 10, ChromaSubsampling::Cs422, true))
            .unwrap();
        assert_eq!((s.planes, s.chroma_div), (3, (2, 1)));
        assert_eq!(s.plane_size(1, 3840, 2160), (1920, 2160));
        let sample = 512.0 / 65535.0;
        assert!((sample * s.code_scale - 512.0).abs() < 1e-3);
    }

    #[test]
    fn eight_bit_h264() {
        let s =
            PlaneSetup::for_layout(&layout("yuv420p", 8, ChromaSubsampling::Cs420, true)).unwrap();
        assert_eq!(
            (s.planes, s.formats[0], s.code_scale),
            (3, PlaneFormat::R8, 255.0)
        );
        assert_eq!(s.plane_size(2, 1921, 1081), (961, 541));
    }

    #[test]
    fn every_known_yuv_layout() {
        use ChromaSubsampling::{Cs420, Cs422, Cs444};
        // (format, depth, chroma, planes, code scale): a sample of normalized value
        // `code / code_scale` must read back as `code`.
        let msb = |depth: i32| 65535.0 / f32::powi(2.0, 16 - depth);
        let cases = [
            ("yuv420p", 8, Cs420, 3, 255.0),
            ("yuvj420p", 8, Cs420, 3, 255.0),
            ("yuv444p", 8, Cs444, 3, 255.0),
            ("yuv420p10le", 10, Cs420, 3, 65535.0),
            ("yuv422p12le", 12, Cs422, 3, 65535.0),
            ("yuv444p16le", 16, Cs444, 3, 65535.0),
            ("nv12", 8, Cs420, 2, 255.0),
            ("nv16", 8, Cs422, 2, 255.0),
            ("nv24", 8, Cs444, 2, 255.0),
            ("p010le", 10, Cs420, 2, msb(10)),
            ("p012le", 12, Cs420, 2, msb(12)),
            ("p016le", 16, Cs420, 2, 65535.0),
            ("p210le", 10, Cs422, 2, msb(10)),
            ("p212le", 12, Cs422, 2, msb(12)),
            ("p410le", 10, Cs444, 2, msb(10)),
            ("p416le", 16, Cs444, 2, 65535.0),
            ("nv20le", 10, Cs422, 2, 65535.0),
        ];
        for (format, depth, chroma, planes, scale) in cases {
            let s = PlaneSetup::for_layout(&layout(format, depth, chroma, true))
                .unwrap_or_else(|| panic!("{format}"));
            assert_eq!(
                (s.planes, s.code_scale, s.bit_depth),
                (planes, scale, depth),
                "{format}"
            );
            let wide = if depth > 8 {
                PlaneFormat::R16
            } else {
                PlaneFormat::R8
            };
            assert_eq!(s.formats[0], wide, "{format}");
        }
    }

    #[test]
    fn rejects_layouts_the_shader_would_misread() {
        use ChromaSubsampling::{Cs420, Cs422, Cs444};
        for (format, depth, chroma, planar) in [
            // Cr before Cb.
            ("nv21", 8, Cs420, true),
            ("nv42", 8, Cs444, true),
            // Big-endian.
            ("p010be", 10, Cs420, true),
            ("yuv420p10be", 10, Cs420, true),
            ("nv20be", 10, Cs422, true),
            // Packed.
            ("yuyv422", 8, Cs422, false),
            ("y210le", 10, Cs422, false),
        ] {
            assert!(
                PlaneSetup::for_layout(&layout(format, depth, chroma, planar)).is_none(),
                "{format}"
            );
        }
        let mut alpha = layout("yuva420p", 8, Cs420, true);
        alpha.alpha = true;
        assert!(PlaneSetup::for_layout(&alpha).is_none());
        assert!(PlaneSetup::for_layout(&layout("odd", 0, Cs420, true)).is_none());
    }

    #[test]
    fn rejects_rgb() {
        assert!(
            PlaneSetup::for_layout(&layout("rgb24", 8, ChromaSubsampling::None, false)).is_none()
        );
    }
}
