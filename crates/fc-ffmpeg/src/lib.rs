//! FFmpeg media provider.
//!
//! Calls the FFmpeg libraries in process (never `ffmpeg.exe`). All FFmpeg types, pointers and
//! ownership stay inside this crate; the rest of Framecut sees `fc-media` types only.
//!
//! Hardware decoding uses FFmpeg's device types in a fixed preference order and is verified by
//! a real decode, never assumed from a codec name. FFmpeg itself abstracts the OS: D3D11VA on
//! Windows, VideoToolbox on macOS and VAAPI or Vulkan on Linux are just entries in that list,
//! so this crate needs no `cfg(target_os)`.
//!
//! Writing works the same way: encoders are tried in a fixed preference order (GPU encoders
//! first, then LGPL-compatible software ones) and each is verified by opening it and encoding
//! a test picture before it is offered (see `encode.rs` and `writer.rs`).

mod audio;
mod convert;
mod encode;
mod frames;
mod hw;
mod probe;
mod video;
mod writer;

use std::path::Path;
use std::sync::Once;

use fc_media::{
    AudioFormat, AudioSession, DecodePreferences, MediaError, MediaProvider, SourceDescription,
    VideoSession,
};

pub use frames::{FfmpegCpuFrame, FfmpegHwFrame};
pub use hw::{HwDeviceKind, available_device_kinds};

pub(crate) const PROVIDER: &str = "ffmpeg";

static INIT: Once = Once::new();

/// Initializes FFmpeg once per process and keeps its logging quiet. Called by every entry
/// point; safe to call repeatedly.
pub fn init() {
    INIT.call_once(|| {
        let _ = ffmpeg_next::init();
        let level = if std::env::var_os("FRAMECUT_FFMPEG_LOG").is_some() {
            ffmpeg_next::util::log::Level::Verbose
        } else {
            ffmpeg_next::util::log::Level::Error
        };
        ffmpeg_next::util::log::set_level(level);
    });
}

/// The FFmpeg provider. Stateless; sessions own their FFmpeg contexts.
#[derive(Debug, Default, Clone, Copy)]
pub struct FfmpegProvider;

impl FfmpegProvider {
    pub fn new() -> FfmpegProvider {
        init();
        FfmpegProvider
    }
}

/// `libavcodec` and `libavformat` versions, for probe records and cache keys.
pub fn library_versions() -> String {
    fn v(n: u32) -> String {
        format!("{}.{}.{}", n >> 16, (n >> 8) & 0xff, n & 0xff)
    }
    // SAFETY: version functions have no preconditions.
    unsafe {
        use ffmpeg_next::ffi;
        format!(
            "avformat {} avcodec {} avutil {}",
            v(ffi::avformat_version()),
            v(ffi::avcodec_version()),
            v(ffi::avutil_version())
        )
    }
}

impl MediaProvider for FfmpegProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    fn version(&self) -> String {
        format!(
            "fc-ffmpeg {} ({})",
            env!("CARGO_PKG_VERSION"),
            library_versions()
        )
    }

    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        init();
        probe::probe(path, self.version())
    }

    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        init();
        Ok(Box::new(video::FfmpegVideoSession::open(
            path, stream, prefs,
        )?))
    }

    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        init();
        Ok(Box::new(audio::FfmpegAudioSession::open(
            path, stream, format,
        )?))
    }

    fn probe_encoder(
        &self,
        video: &fc_media::VideoEncoding,
        prefs: &fc_media::EncodePreferences,
    ) -> fc_media::EncoderProbe {
        init();
        encode::probe(video, prefs)
    }

    fn create_writer(
        &self,
        path: &Path,
        spec: &fc_media::WriterSpec,
        prefs: &fc_media::EncodePreferences,
    ) -> Result<Box<dyn fc_media::MediaWriter>, MediaError> {
        init();
        Ok(Box::new(writer::FfmpegWriter::create(path, spec, prefs)?))
    }
}

pub(crate) fn ff_err(context: &str, e: impl std::fmt::Display) -> MediaError {
    MediaError::Provider {
        provider: PROVIDER,
        message: format!("{context}: {e}"),
    }
}

pub(crate) fn open_input(path: &Path) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    if !path.exists() {
        return Err(MediaError::NotFound(path.to_path_buf()));
    }
    ffmpeg_next::format::input(path).map_err(|e| ff_err(&format!("open {}", path.display()), e))
}

/// Opens a container for decoding without `avformat_find_stream_info`, which decodes
/// frames to fill in parameters a session doesn't need (hundreds of milliseconds for 4K
/// H.264). Containers like MOV and MP4 carry everything decoders need in their headers.
/// Probing for the catalog still uses [`open_input`].
pub(crate) fn open_input_for_decoding(path: &Path) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    use ffmpeg_next::ffi;
    if !path.exists() {
        return Err(MediaError::NotFound(path.to_path_buf()));
    }
    let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| MediaError::Unsupported(format!("path with NUL: {}", path.display())))?;
    let mut ctx = std::ptr::null_mut();
    // SAFETY: out-parameter open; on failure FFmpeg frees the context and leaves it null.
    let r = unsafe { ffi::avformat_open_input(&mut ctx, c_path.as_ptr(), std::ptr::null(), std::ptr::null_mut()) };
    if r < 0 || ctx.is_null() {
        return Err(ff_err(&format!("open {}", path.display()), ffmpeg_next::Error::from(r)));
    }
    // SAFETY: a successfully opened input context, owned by the wrapper from here on.
    let input = unsafe { ffmpeg_next::format::context::Input::wrap(ctx) };
    // Containers without codec parameters in their headers (raw streams, some MPEG-TS)
    // still need the probe.
    let complete = input.streams().all(|s| unsafe {
        let par = &*s.parameters().as_ptr();
        match par.codec_type {
            ffi::AVMediaType::AVMEDIA_TYPE_VIDEO => par.codec_id != ffi::AVCodecID::AV_CODEC_ID_NONE && par.width > 0 && par.height > 0,
            ffi::AVMediaType::AVMEDIA_TYPE_AUDIO => par.codec_id != ffi::AVCodecID::AV_CODEC_ID_NONE && par.sample_rate > 0,
            // Timecode and metadata tracks are never decoded.
            _ => true,
        }
    });
    if !complete {
        drop(input);
        return open_input(path);
    }
    Ok(input)
}
