//! CPU reference color math for Framecut.
//!
//! Every GPU shader that touches color must match these functions; the tests here are the
//! contract. Everything is `f64`, platform-independent and free of GPU, codec and UI code.
//!
//! The pipeline, one module per concern (see [`pipeline`] for the step functions):
//!
//! 1. [`yuv`]: Y′CbCr code values to R′G′B′ (BT.601 / BT.709 / BT.2020 NCL, limited or full
//!    range, 8 to 16 bits).
//! 2. [`transfer`]: the input profile's curve to scene light (Rec.709, sRGB, BT.1886,
//!    Apple Log, a generic log family and 1D tables). PQ and HLG are detected and flagged.
//! 3. [`primaries`]: matrices between RGB spaces, computed from xy chromaticities, into the
//!    working space: scene-linear Rec.2020 primaries, D65 ([`WORKING_SPACE`]).
//! 4. Grade in the working space: exposure and white balance gains, then contrast and
//!    saturation.
//! 5. Output transform to Rec.709 display, with a highlight shoulder for sources (such as
//!    camera log) whose signal holds light above diffuse white.
//!
//! [`profile`] holds input profiles as data (JSON files, two built in) with metadata
//! matching, and [`lut`] parses and samples `.cube` LUTs.

pub mod lut;
pub mod mat3;
pub mod pipeline;
pub mod primaries;
pub mod profile;
pub mod transfer;
pub mod yuv;

pub use lut::{CubeError, CubeLut, Interpolation, Lut1d, Lut3d};
pub use mat3::Mat3;
pub use pipeline::{Grade, Look, OutputTransform, ReferencePipeline, Shoulder};
pub use primaries::{Chromaticity, D65, Primaries, RgbSpace, rgb_to_rgb_matrix};
pub use profile::{InputProfile, ProfileError, ProfileRegistry, Selection, SourceHints};
pub use transfer::{TaggedTransfer, TransferCurve, UnhandledTransfer};
pub use yuv::{BitDepth, Range, YuvFormat, YuvMatrix};

/// The working space: scene-linear light with Rec.2020 primaries and a D65 white.
pub const WORKING_SPACE: RgbSpace = RgbSpace::REC2020;
