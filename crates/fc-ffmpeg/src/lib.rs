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
#[cfg(test)]
mod crop_tests;
#[cfg(test)]
mod cut_off_tests;
mod damage;
#[cfg(test)]
mod damage_tests;
mod encode;
mod frame_times;
mod frames;
mod gain;
mod gaps;
#[cfg(test)]
mod gaps_tests;
mod hw;
mod log;
#[cfg(test)]
mod malformed_tests;
mod probe;
mod raw;
#[cfg(test)]
mod sound_tests;
#[cfg(test)]
mod testutil;
mod times;
mod video;
mod writer;

use std::ffi::CString;
use std::path::Path;
use std::sync::Once;

use fc_core::Time;
use fc_media::{
    AudioFormat, AudioSession, DamagePolicy, DecodeControl, DecodePreferences, FrameTimes,
    MediaError, MediaProvider, SourceDescription, StreamTimes, VideoSession,
};
use ffmpeg_next::ffi;

pub use frames::{FfmpegCpuFrame, FfmpegHwFrame};
pub use hw::{HwDeviceKind, available_device_kinds};

pub(crate) const PROVIDER: &str = "ffmpeg";

/// Bump when probing or stream timing code changes what it reports for the same file, so
/// probe caches keyed by [`MediaProvider::version`] are rebuilt.
pub const PROBE_REVISION: u32 = 5;

/// `AVERROR(EAGAIN)` with this platform's `EAGAIN` (11 on Windows and Linux, 35 on macOS).
pub(crate) const AVERROR_EAGAIN: i32 = ffi::AVERROR(ffmpeg_next::util::error::EAGAIN);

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
        log::install();
    });
}

/// What audio sessions opened without a [`DamagePolicy`] of their own
/// ([`MediaProvider::open_audio`]) do with damaged data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DamagedAudio {
    /// Skip the packet and go on: a moment of silence is better than losing the rest of the
    /// sound. For playback and previews.
    #[default]
    Skip,
    /// Report it, as [`DamagePolicy::Report`] describes. For export, where a dropout must not
    /// pass unnoticed.
    Fail,
}

/// Extra options for the video encoders of every writer, for measuring encoder tuning:
/// `KEY=VALUE` pairs by FFmpeg's names, separated by commas (for example
/// `quality=balanced,async_depth=8`). They are applied after Framecut's own settings and
/// override them; options the encoder doesn't use, and malformed entries, are reported in
/// [`fc_media::WriterInfo`]'s warnings. Encoder checks
/// ([`MediaProvider::probe_encoder`]) don't use them.
pub const ENCODER_OPTIONS_ENV: &str = "FRAMECUT_ENCODER_OPTIONS";

/// The options in [`ENCODER_OPTIONS_ENV`], and its entries that aren't `KEY=VALUE`.
pub fn encoder_options_from_env() -> (Vec<(String, String)>, Vec<String>) {
    let text = std::env::var(ENCODER_OPTIONS_ENV).unwrap_or_default();
    let (mut options, mut malformed) = (Vec::new(), Vec::new());
    for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        match entry.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => {
                options.push((k.trim().to_string(), v.trim().to_string()))
            }
            _ => malformed.push(entry.to_string()),
        }
    }
    (options, malformed)
}

/// The FFmpeg provider. Sessions own their FFmpeg contexts; the provider only holds
/// settings for the sessions it opens.
#[derive(Debug, Default, Clone, Copy)]
pub struct FfmpegProvider {
    damaged_audio: DamagedAudio,
}

impl FfmpegProvider {
    /// Damaged audio is skipped ([`DamagedAudio::Skip`]).
    pub fn new() -> FfmpegProvider {
        init();
        FfmpegProvider::default()
    }

    /// Audio sessions this provider opens handle damage per `policy`, also those opened with
    /// [`DamagePolicy::Tolerate`]. For callers that can't pass a policy on; prefer
    /// [`MediaProvider::open_audio_with`].
    pub fn with_damaged_audio(mut self, policy: DamagedAudio) -> FfmpegProvider {
        self.damaged_audio = policy;
        self
    }
}

/// `libavcodec` and `libavformat` versions, for probe records and cache keys.
pub fn library_versions() -> String {
    fn v(n: u32) -> String {
        format!("{}.{}.{}", n >> 16, (n >> 8) & 0xff, n & 0xff)
    }
    // SAFETY: version functions have no preconditions.
    unsafe {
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
            "fc-ffmpeg {} probe {PROBE_REVISION} ({})",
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
        self.open_audio_with(path, stream, format, DamagePolicy::Tolerate)
    }

    fn open_audio_with(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: DamagePolicy,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        init();
        let damage = match self.damaged_audio {
            DamagedAudio::Skip => damage,
            DamagedAudio::Fail => DamagePolicy::Report,
        };
        Ok(Box::new(audio::FfmpegAudioSession::open(
            path, stream, format, damage,
        )?))
    }

    fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        init();
        times::stream_times(path, stream, None)
    }

    fn frame_times(
        &self,
        path: &Path,
        stream: u32,
        control: &DecodeControl,
    ) -> Result<FrameTimes, MediaError> {
        init();
        frame_times::frame_times(path, stream, control)
    }

    fn is_gap(
        &self,
        path: &Path,
        stream: u32,
        after: Time,
        before: Time,
    ) -> Result<bool, MediaError> {
        init();
        gaps::is_gap(path, stream, after, before)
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

/// `path` as the UTF-8 C string FFmpeg's file functions take (on Windows FFmpeg converts it
/// to UTF-16). Paths that aren't valid Unicode, or contain NUL, are refused rather than
/// silently changed into another file name. FFmpeg takes what is before a colon for a
/// protocol, so relative paths with one say that they are files.
pub(crate) fn c_path(path: &Path) -> Result<CString, MediaError> {
    path.to_str()
        .and_then(|s| {
            let protocol = path.is_relative() && s.contains(':');
            CString::new(format!("{}{s}", if protocol { "file:" } else { "" })).ok()
        })
        .ok_or_else(|| {
            MediaError::Unsupported(format!(
                "file name FFmpeg can't open (not valid Unicode): {}",
                path.display()
            ))
        })
}

/// Opens a container without reading any packets.
fn open_container(path: &Path) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    open_container_with(path, None)
}

/// [`open_container`] with an I/O interrupt callback installed before anything is read:
/// FFmpeg calls it from blocking reads and seeks (on the thread doing them) and gives up
/// with `AVERROR_EXIT` when it returns non-zero. It stays installed for the input's life, so
/// its `opaque` must outlive the input. It interrupts cooperating I/O only, never codec or
/// driver calls.
fn open_container_with(
    path: &Path,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    if !path.exists() {
        return Err(MediaError::NotFound(path.to_path_buf()));
    }
    let c_path = c_path(path)?;
    let mut ctx = std::ptr::null_mut();
    if let Some(cb) = interrupt {
        // SAFETY: a fresh context, handed to `avformat_open_input` below, which takes it over
        // (and frees it on failure).
        unsafe {
            ctx = ffi::avformat_alloc_context();
            if ctx.is_null() {
                return Err(ff_err("open", "out of memory"));
            }
            (*ctx).interrupt_callback = cb;
        }
    }
    // SAFETY: out-parameter open; on failure FFmpeg frees the context and leaves it null.
    let r = unsafe {
        ffi::avformat_open_input(
            &mut ctx,
            c_path.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if r < 0 || ctx.is_null() {
        return Err(ff_err(
            &format!("open {}", path.display()),
            ffmpeg_next::Error::from(r),
        ));
    }
    // SAFETY: a successfully opened input context, owned (and closed) by the wrapper.
    Ok(unsafe { ffmpeg_next::format::context::Input::wrap(ctx) })
}

/// Opens a container and fills in stream parameters by reading (and if needed decoding) the
/// first packets: what probing for the catalog needs.
pub(crate) fn open_input(path: &Path) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    open_input_with(path, None)
}

/// [`open_input`] with an I/O interrupt callback (see [`open_container_with`]).
fn open_input_with(
    path: &Path,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    find_stream_info(open_container_with(path, interrupt)?, path)
}

/// [`open_input`] for pictures whose size and pixel format aren't known from its first 5 MB: a
/// recording that starts between two keyframes, as one cut out of a broadcast does, has the
/// first one it can be decoded from after that.
pub(crate) fn open_input_far(
    path: &Path,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    let mut input = open_container(path)?;
    // SAFETY: an open input context.
    unsafe {
        let ctx = input.as_mut_ptr();
        (*ctx).probesize = 64 << 20;
        (*ctx).max_analyze_duration = 60 * i64::from(ffi::AV_TIME_BASE);
    }
    find_stream_info(input, path)
}

fn find_stream_info(
    mut input: ffmpeg_next::format::context::Input,
    path: &Path,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    // SAFETY: an open input context.
    let r = unsafe { ffi::avformat_find_stream_info(input.as_mut_ptr(), std::ptr::null_mut()) };
    if r < 0 {
        return Err(ff_err(
            &format!("read stream info of {}", path.display()),
            ffmpeg_next::Error::from(r),
        ));
    }
    // SAFETY: an open input, whose format is a static description with a name.
    unsafe {
        let ctx = input.as_mut_ptr();
        if convert::cstr((*(*ctx).iformat).name).as_deref() == Some("mxf") {
            // Without an index (half-copied files) the demuxer would guess from this where a
            // time is, and say that it is there. Without this it refuses to seek.
            (*ctx).bit_rate = 0;
        }
    }
    Ok(input)
}

/// Opens a container for decoding without `avformat_find_stream_info`, which decodes
/// frames to fill in parameters a session doesn't need (hundreds of milliseconds for 4K
/// H.264). Containers like MOV and MP4 carry everything decoders need in their headers;
/// for the others this falls back to [`open_input`].
pub(crate) fn open_input_for_decoding(
    path: &Path,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    open_input_for_decoding_with(path, None)
}

/// [`open_input_for_decoding`] with an I/O interrupt callback (see [`open_container_with`]).
pub(crate) fn open_input_for_decoding_with(
    path: &Path,
    interrupt: Option<ffi::AVIOInterruptCB>,
) -> Result<ffmpeg_next::format::context::Input, MediaError> {
    let input = open_container_with(path, interrupt)?;
    // Containers without codec parameters in their headers (raw streams, some MPEG-TS), or
    // without headers (MPEG program streams), still need the probe.
    let complete = input.nb_streams() > 0
        && input.streams().all(|s| {
            // SAFETY: parameters of a stream of an open input.
            let par = unsafe { &*s.parameters().as_ptr() };
            // SAFETY: the same parameters.
            let (id, medium) = unsafe { (raw::codec_id(par), raw::media_type(par)) };
            let known = id != ffi::AVCodecID::AV_CODEC_ID_NONE as i32;
            match medium {
                raw::VIDEO => known && par.width > 0 && par.height > 0,
                raw::AUDIO => known && par.sample_rate > 0,
                // Timecode and metadata tracks are never decoded.
                _ => true,
            }
        });
    if complete {
        Ok(input)
    } else {
        open_input_with(path, interrupt)
    }
}

/// FFmpeg's decoder for a codec id.
pub(crate) fn decoder_for(id: i32) -> Result<ffmpeg_next::Codec, MediaError> {
    let codec = raw::find_decoder(id).ok_or_else(|| {
        MediaError::Unsupported(format!("no decoder for {}", raw::codec_name(id)))
    })?;
    // SAFETY: a codec of libavcodec's static list.
    Ok(unsafe { ffmpeg_next::Codec::wrap(codec) })
}

/// Tells the demuxer to skip every stream but `keep`, so it doesn't read their data where the
/// container allows (MOV and MP4 seek past it). Decoding a stream of a large original then
/// reads only that stream.
pub(crate) fn discard_other_streams(input: &mut ffmpeg_next::format::context::Input, keep: usize) {
    // SAFETY: an open input; `streams` has `nb_streams` valid entries.
    unsafe {
        let ctx = input.as_mut_ptr();
        for i in 0..(*ctx).nb_streams as usize {
            let st = *(*ctx).streams.add(i);
            (*st).discard = if i == keep {
                ffi::AVDiscard::AVDISCARD_DEFAULT
            } else {
                ffi::AVDiscard::AVDISCARD_ALL
            };
        }
    }
}

/// Reads the next packet into `packet`, releasing the one it held first (`av_read_frame`
/// overwrites a packet without freeing it when it comes from the demuxer's queue).
pub(crate) fn read_packet(
    packet: &mut ffmpeg_next::Packet,
    input: &mut ffmpeg_next::format::context::Input,
) -> Result<(), ffmpeg_next::Error> {
    use ffmpeg_next::packet::Mut as _;
    // SAFETY: unref of an owned packet leaves it blank, which is what `av_read_frame` wants.
    unsafe { ffi::av_packet_unref(packet.as_mut_ptr()) };
    packet.read(input)
}

/// The failure of the disk or the network behind `input` since this was asked last. A read
/// that fails half way comes back from FFmpeg as a packet cut short or as the end of the file.
pub(crate) fn io_failure(input: &mut ffmpeg_next::format::context::Input) -> Option<i32> {
    // SAFETY: an open input; `pb` is null or its I/O context.
    let pb = unsafe { (*input.as_mut_ptr()).pb.as_mut() }?;
    let code = std::mem::take(&mut pb.error);
    (code < 0 && code != ffi::AVERROR_EOF).then_some(code)
}

/// FFmpeg's message for an error code.
pub(crate) fn av_err(code: i32) -> String {
    let mut buf = [0 as std::os::raw::c_char; 128];
    // SAFETY: buffer and length match; FFmpeg always NUL-terminates.
    unsafe { ffi::av_strerror(code, buf.as_mut_ptr(), buf.len()) };
    convert::cstr(buf.as_ptr()).unwrap_or_else(|| format!("error {code}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colons_in_file_names_name_no_protocol() {
        let url = |p: &Path| c_path(p).unwrap().into_string().unwrap();
        for name in ["take:1.mov", "file:take.mov", "concat:a|b"] {
            assert_eq!(url(Path::new(name)), format!("file:{name}"));
        }
        assert_eq!(url(Path::new("take.mov")), "take.mov");
        let absolute = std::env::temp_dir().join("take:1.mov");
        assert_eq!(url(&absolute), absolute.to_str().unwrap());
        assert!(c_path(Path::new("nul\0.mov")).is_err());
    }
}
