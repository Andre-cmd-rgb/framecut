//! Media provider contracts.
//!
//! The engine asks for sources, frames and samples through these types. Providers (FFmpeg
//! today; vendor SDKs or OS frameworks later) implement [`MediaProvider`] and keep their
//! library objects private. Nothing here names a codec library, GPU API or operating system
//! beyond the opaque [`GpuApi`] tag on GPU surfaces.
//!
//! This is a shared contract: a change here updates its tests and every provider in the same
//! change (see `AGENTS.md`).

pub mod audio;
pub mod error;
pub mod frame;
pub mod frame_times;
pub mod provider;
pub mod source;
pub mod writer;

pub use audio::{AudioBlock, AudioFormat, AudioSession};
pub use error::{DamageKind, MediaError};
pub use frame::{
    CpuPlanes, DeviceLoss, DeviceLossKind, FrameData, GpuApi, GpuDevice, GpuSurface, NativeTexture,
    Rect, VideoFrame,
};
pub use frame_times::FrameTimes;
pub use provider::{
    DamagePolicy, DecodeControl, DecodeCounters, DecodePath, DecodePreferences, Fallback,
    FallbackCause, HardwarePreference, Keyframes, MediaProvider, ProviderRegistry, StreamTimes,
    VideoSession, VideoSessionInfo,
};
pub use source::{
    AudioStreamInfo, ChromaSubsampling, ColorPrimaries, ColorRange, ColorTags, MatrixCoefficients,
    PixelLayout, SourceDescription, StreamDescription, StreamKind, TransferCharacteristic,
    VideoStreamInfo,
};
pub use writer::{
    AudioCodec, AudioEncoding, Container, EncodePreferences, EncoderCheck, EncoderInfo,
    EncoderProbe, MediaWriter, ProResProfile, RateControl, Rgba16Picture, VideoCodec,
    VideoEncoding, WriteSummary, WriterInfo, WriterSpec, WriterTimes,
};
