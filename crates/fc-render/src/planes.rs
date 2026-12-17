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
    /// yet (RGB, alpha, packed 4:2:2).
    pub fn for_layout(layout: &PixelLayout) -> Option<PlaneSetup> {
        let chroma_div = match layout.chroma {
            ChromaSubsampling::Cs420 => (2, 2),
            ChromaSubsampling::Cs422 => (2, 1),
            ChromaSubsampling::Cs444 => (1, 1),
            ChromaSubsampling::None => return None,
        };
        let depth = layout.bit_depth;
        let name = layout.format.as_str();
        let semi_planar = matches!(
            name,
            "nv12" | "p010le" | "p016le" | "p012le" | "nv16" | "p210le" | "p216le"
        );
        let wide = depth > 8;
        let (single, pair) = if wide {
            (PlaneFormat::R16, PlaneFormat::Rg16)
        } else {
            (PlaneFormat::R8, PlaneFormat::Rg8)
        };
        let code_scale = if !wide {
            255.0
        } else if semi_planar {
            // MSB-aligned: the code sits in the top `depth` bits.
            65535.0 / f32::powi(2.0, 16 - depth as i32)
        } else if name.ends_with("le") {
            65535.0
        } else {
            return None;
        };
        if layout.alpha {
            return None;
        }
        Some(if semi_planar {
            PlaneSetup {
                planes: 2,
                formats: [single, pair, pair],
                chroma_div,
                code_scale,
                bit_depth: depth,
            }
        } else if layout.planar {
            PlaneSetup {
                planes: 3,
                formats: [single, single, single],
                chroma_div,
                code_scale,
                bit_depth: depth,
            }
        } else {
            return None;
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
    fn rejects_rgb() {
        assert!(
            PlaneSetup::for_layout(&layout("rgb24", 8, ChromaSubsampling::None, false)).is_none()
        );
    }
}
