//! Providers and the registry the engine queries.
//!
//! Every provider registers once at startup. The engine never names a provider, codec or
//! vendor; it asks the registry, which tries providers in registration order.

use std::fmt::Debug;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use fc_core::{Rational, Time};

use crate::{
    AudioFormat, AudioSession, FrameTimes, GpuDevice, MediaError, SourceDescription, VideoFrame,
};

/// Whether to try the GPU decoder. The power policy and playback planner set this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HardwarePreference {
    /// Use hardware when a verified path exists, else software.
    Prefer,
    /// Fail with [`MediaError::PathUnavailable`] rather than fall back.
    Require,
    /// Software only, for example for reference comparisons.
    Avoid,
}

/// What a session does when the file turns out to be damaged.
///
/// [`DamagePolicy::Report`] is a promise: a provider that can't keep it for a stream refuses
/// to open the session with [`MediaError::Unsupported`]. A session that reports damage
/// returns [`MediaError::Damaged`] for
///
/// - a packet the decoder refuses, or whose data the file cuts short;
/// - a picture or block of sound the decoder marks as decoded with errors, and samples that
///   are no numbers;
/// - a picture whose packet was read but that never came out of the decoder;
/// - data that ends before the last packet the container lists. Only containers that list
///   every packet up front can tell (MOV and MP4 do). Elsewhere a file cut short looks like
///   a shorter one, so a consumer that knows how long its source must be checks that too.
///
/// Damage is reported in presentation order, in place of what it spoiled: everything shown
/// before it is returned first. Damage found on the way to a seek target counts, since the
/// target may be built from the damaged picture. After the error the session is usable:
/// reading on returns what follows (perhaps with more errors), and a seek goes anywhere.
///
/// Not damage, and never reported: pictures and samples the container hides (edit lists,
/// audio priming and padding), pictures that can't be decoded because the stream or a seek
/// starts between them and their references (leading B-frames of an open group of pictures),
/// packets without data, tags and padding around the frames of a file that is nothing but
/// frames (MP3), sound whose last packet is cut in a container that doesn't list its packets
/// (a recording that was stopped, a WAV file without its length), and the real end of the
/// stream.
///
/// What a decoder can't see is not reported either: flipped bits that still decode to a
/// (wrong) picture, and damage inside pictures a GPU decodes, which drivers don't tell. Use
/// [`HardwarePreference::Avoid`] where that matters more than speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DamagePolicy {
    /// Skip what can't be decoded and go on, up to a run of damage long enough that the file
    /// is useless. For playback, thumbnails and waveforms: a missing frame or a moment of
    /// silence is better than losing the rest.
    #[default]
    Tolerate,
    /// Return [`MediaError::Damaged`]. For export and verification, where a frozen picture
    /// or a dropout must not pass unnoticed.
    Report,
}

/// Build with `..Default::default()` so new fields don't break callers.
#[derive(Debug, Clone)]
pub struct DecodePreferences {
    pub hardware: HardwarePreference,
    /// Upper bound on decoder threads, from the power profile. 0 lets the provider choose.
    pub max_threads: u16,
    /// When hardware decodes, keep frames on the GPU instead of copying them to the CPU.
    pub keep_on_gpu: bool,
    /// Decode on this device so the renderer can sample frames directly. When `None`, a
    /// provider may open its own device, and GPU frames may need a copy before rendering.
    /// When set, GPU frames come only from this device: a provider that can't decode on it
    /// delivers CPU frames instead (a renderer must never get another device's textures).
    pub device: Option<Arc<dyn GpuDevice>>,
    /// Extra frames the consumer holds at once (render queue, history). Hardware decoders
    /// with fixed surface pools grow them by this much.
    pub frames_held: u16,
    /// Whether damaged pictures are skipped or reported.
    pub damage: DamagePolicy,
}

impl Default for DecodePreferences {
    fn default() -> Self {
        DecodePreferences {
            hardware: HardwarePreference::Prefer,
            max_threads: 0,
            keep_on_gpu: true,
            device: None,
            frames_held: 4,
            damage: DamagePolicy::Tolerate,
        }
    }
}

/// How an open session actually decodes. Recorded in every playback trace.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DecodePath {
    Software {
        threads: u16,
    },
    /// `device` is the provider's name for the hardware path, for example `d3d11va`.
    Hardware {
        device: String,
        gpu_frames: bool,
    },
}

/// What kept a session from the path it prefers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackCause {
    /// Hardware can't decode the stream: not its codec, or not this profile, bit depth,
    /// chroma or size.
    Format,
    /// No hardware that decodes video could be opened.
    NoDevice,
    /// The hardware decoder failed on a picture.
    Failed,
    /// Decoders can't use the device the consumer draws with, which could have taken their
    /// frames where they are.
    NotShared,
}

/// Why a session decodes in software, or copies its frames out of the hardware.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fallback {
    pub cause: FallbackCause,
    /// The provider's own words, for logs and reports. The user reads the cause.
    pub detail: String,
}

impl Fallback {
    pub fn new(cause: FallbackCause, detail: impl Into<String>) -> Fallback {
        Fallback {
            cause,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Fallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoSessionInfo {
    pub provider: &'static str,
    pub decoder: String,
    pub path: DecodePath,
    /// Why the preferred path was not used, if it wasn't: decoding in software, or hardware
    /// frames copied to CPU memory although the consumer asked to keep them on the GPU (a
    /// renderer device decoders can't use, for one).
    pub fallback_reason: Option<Fallback>,
}

/// Where a stream's pictures start and end, read from packet timestamps without decoding. Of a
/// stream of sound, its packets take the place of pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StreamTimes {
    /// Presentation time of the first picture shown (the earliest one of the first group of
    /// pictures, ignoring packets the container marks to be dropped, such as frames before
    /// an edit list's start).
    pub first: Time,
    /// Presentation time of the last picture shown.
    pub last: Time,
    /// How long the last picture is shown, when the container records it (see
    /// [`StreamTimes::last_length`]).
    pub last_duration: Option<Time>,
    /// The file says the pictures go on, for longer than leaving some out explains
    /// ([`StreamTimes::is_cut_off`]). Only for containers that say how long each stream is.
    pub cut_off: bool,
}

impl StreamTimes {
    /// How many pictures' time a file may say it goes on after its last one: as many as H.264
    /// and HEVC can store ahead of ones shown before them, which is what cutting without
    /// encoding leaves out.
    const MAX_LEFT_OUT: i64 = 16;

    /// Whether a file whose last picture ends at `end`, each shown for `length`, lost its last
    /// ones, as a half-copied file did, when it says that they go on until `declared`.
    pub fn is_cut_off(end: Time, length: Time, declared: Time) -> bool {
        declared > end + length.scale(Rational::from_int(Self::MAX_LEFT_OUT))
    }

    /// How long the last picture is shown: as long as the container says, or `usual`, the
    /// stream's average frame. Writers that don't know give the last picture next to nothing
    /// (see [`StreamTimes::is_seen`]); a picture nobody can see would drop off the end of every
    /// clip.
    pub fn last_length(&self, usual: Option<Time>) -> Option<Time> {
        let said = self.last_duration.filter(|d| *d > Time::ZERO);
        match usual.filter(|u| *u > Time::ZERO) {
            Some(usual) => Some(said.filter(|d| Self::is_seen(*d, usual)).unwrap_or(usual)),
            None => said,
        }
    }

    /// Whether a picture shown for `length` was meant to be seen: for half as long as is
    /// `usual`, or for a frame of 60 a second (rounded to milliseconds). The usual can be
    /// seconds, in a slide show or a recording of a screen where little moves.
    pub fn is_seen(length: Time, usual: Time) -> bool {
        length + length >= usual || length >= Time::from_seconds(Rational::new(1, 64))
    }
}

/// Lets a caller stop decoding work nobody wants any more (a newer seek, a pause, an edit).
///
/// The control shares a generation counter with whoever cancels: the work is cancelled once
/// the counter moves away from the value the control expects. Checking is one atomic load,
/// so a provider can check between packets and frames; cloning shares the counter.
#[derive(Debug, Clone, Default)]
pub struct DecodeControl {
    generation: Option<Arc<AtomicU64>>,
    expected: u64,
}

impl DecodeControl {
    /// A control that is never cancelled.
    pub fn none() -> DecodeControl {
        DecodeControl::default()
    }

    /// Cancelled once `generation` holds anything but `expected`.
    pub fn new(generation: Arc<AtomicU64>, expected: u64) -> DecodeControl {
        DecodeControl {
            generation: Some(generation),
            expected,
        }
    }

    /// Cancelled once `generation` moves on from its value now.
    pub fn current(generation: &Arc<AtomicU64>) -> DecodeControl {
        DecodeControl::new(Arc::clone(generation), generation.load(Ordering::Acquire))
    }

    pub fn is_cancelled(&self) -> bool {
        self.generation
            .as_ref()
            .is_some_and(|g| g.load(Ordering::Acquire) != self.expected)
    }

    /// [`MediaError::Cancelled`] once cancelled.
    pub fn check(&self) -> Result<(), MediaError> {
        if self.is_cancelled() {
            Err(MediaError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// The counter and the value it must keep, for a provider that checks from a callback
    /// (an I/O interrupt callback, for one); `None` for a control that is never cancelled.
    /// The counter lives as long as this control.
    pub fn watch(&self) -> Option<(&AtomicU64, u64)> {
        self.generation.as_deref().map(|g| (g, self.expected))
    }
}

/// Work a video session has done since it opened, for traces. Counts only grow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeCounters {
    /// Compressed packets handed to the decoder.
    pub packets: u64,
    /// Pictures the decoder produced, including those decoded only to reach a seek target
    /// (preroll) and never returned.
    pub frames: u64,
}

/// The keyframes on both sides of a time, as far as the container's index tells: about when
/// each is shown. Containers index when a picture is decoded, so the times may be off by the
/// few pictures a decoder reorders; the picture itself has the real one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Keyframes {
    /// The last one at or before the time.
    pub before: Option<Time>,
    /// The first one after it.
    pub after: Option<Time>,
}

impl Keyframes {
    /// The one nearer to `time`; of two as near, the one before.
    pub fn nearest(&self, time: Time) -> Option<Time> {
        match (self.before, self.after) {
            (Some(before), Some(after)) if after - time < time - before => Some(after),
            (before, after) => before.or(after),
        }
    }
}

/// Sequential video decoding with exact seeking.
pub trait VideoSession: Send + Debug {
    fn info(&self) -> &VideoSessionInfo;
    /// Packets and pictures decoded so far. Providers that don't count report zeros.
    fn counters(&self) -> DecodeCounters {
        DecodeCounters::default()
    }
    /// After this call, [`VideoSession::next_frame`] returns the frame displayed at `time`
    /// (the last frame whose pts is at or before `time`), then the frames after it.
    fn seek(&mut self, time: Time) -> Result<(), MediaError>;
    /// The next frame in presentation order, or `None` at the end of the stream.
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, MediaError>;
    /// [`VideoSession::seek`] that gives up with [`MediaError::Cancelled`] once `control` is
    /// cancelled. A cancelled seek may not have moved: seek again before reading. Seeking
    /// again while a seek's frame wasn't returned yet (one cut short) may go on with its
    /// preroll toward the new time instead of starting over, when it can still land there
    /// exactly.
    fn seek_with(&mut self, time: Time, control: &DecodeControl) -> Result<(), MediaError> {
        control.check()?;
        self.seek(time)
    }
    /// [`VideoSession::next_frame`] that stops with [`MediaError::Cancelled`] (neither the
    /// end of the stream nor a failure) once `control` is cancelled. Providers check as
    /// often as they can, between packets and frames and through the preroll to a seek
    /// target. Cancelling loses nothing: the next call, or a seek to the same time, goes on
    /// from where this one stopped and returns exactly what it would have. The default
    /// checks before decoding only.
    fn next_frame_with(
        &mut self,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        control.check()?;
        self.next_frame()
    }
    /// The keyframes around `time`, at once: without reading the file or decoding. `None` when
    /// the session doesn't know them, or can't decode one alone
    /// ([`VideoSession::keyframe_with`]). It may learn them later, with a seek.
    fn keyframes_around(&self, time: Time) -> Option<Keyframes> {
        let _ = time;
        None
    }
    /// The picture of the keyframe nearest to `near`, decoded alone, for showing something
    /// near a place at once while the exact picture there takes many pictures of decoding. An
    /// approximation: it is the picture shown at its own [`VideoFrame::pts`], which is all
    /// that is known about it, not even what shows next. `None` when there is none that can
    /// be decoded alone.
    ///
    /// Apart from the time it takes, nothing changes for [`VideoSession::next_frame`]: it goes
    /// on after the frame it returned last. It has to find that place again though, so ask for
    /// a keyframe before a seek rather than while decoding on. Cancelled like
    /// [`VideoSession::seek_with`].
    fn keyframe_with(
        &mut self,
        near: Time,
        control: &DecodeControl,
    ) -> Result<Option<VideoFrame>, MediaError> {
        let _ = (near, control);
        Ok(None)
    }
    /// Continues with another file of the same format, keeping the decoder (and its
    /// hardware surfaces), which avoids the cost of creating a decoder at a cut. Returns
    /// `Ok(false)` and changes nothing when the formats differ or the provider can't switch.
    /// After a switch, seek before reading frames.
    fn switch_source(&mut self, path: &std::path::Path, stream: u32) -> Result<bool, MediaError> {
        let _ = (path, stream);
        Ok(false)
    }
}

pub trait MediaProvider: Send + Sync + Debug {
    /// Stable short name, for example `ffmpeg`.
    fn name(&self) -> &'static str;
    /// Library and provider version, recorded with probe results and caches.
    fn version(&self) -> String;
    fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError>;
    fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError>;
    fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError>;
    /// [`MediaProvider::open_audio`] with a choice of what to do about damage. The default
    /// refuses to report it rather than promise what `open_audio` may not do; a provider
    /// that wraps another forwards this method like the rest.
    fn open_audio_with(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: DamagePolicy,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        match damage {
            DamagePolicy::Tolerate => self.open_audio(path, stream, format),
            DamagePolicy::Report => Err(MediaError::Unsupported(format!(
                "{} does not report damaged sound",
                self.name()
            ))),
        }
    }
    /// First and last presentation times of video or audio stream `stream`, from packet
    /// timestamps (the first group of pictures, then the last one), without decoding. Cheaper
    /// than decoding and more exact than the container's declared duration. A stream nothing is
    /// there of is [`MediaError::Damaged`]. Providers that can't do this report
    /// [`MediaError::Unsupported`].
    fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        let _ = (path, stream);
        Err(MediaError::Unsupported(format!(
            "{} does not read packet times",
            self.name()
        )))
    }
    /// The presentation time of every picture video stream `stream` shows, without decoding,
    /// in the file's own time ([`VideoFrame::pts`]). Quick when the file's index holds them;
    /// otherwise the whole stream is read, so call it off the UI thread and cancel it with
    /// `control` when nobody wants the answer any more. Providers that can't do this report
    /// [`MediaError::Unsupported`].
    fn frame_times(
        &self,
        path: &Path,
        stream: u32,
        control: &DecodeControl,
    ) -> Result<FrameTimes, MediaError> {
        let _ = (path, stream, control);
        Err(MediaError::Unsupported(format!(
            "{} does not read picture times",
            self.name()
        )))
    }
    /// Whether the file itself holds no picture of video stream `stream` between two that a
    /// decoder returned one after the other, shown at `after` and `before`. Files cut or
    /// joined without encoding have such holes: the last pictures in decoding order are left
    /// out, some of which are shown before pictures that are there. `false` when the file has
    /// a picture there, which the decoder lost, or when one may have been lost in reading.
    /// Read from packets without decoding. Providers that can't tell report
    /// [`MediaError::Unsupported`].
    fn is_gap(
        &self,
        path: &Path,
        stream: u32,
        after: Time,
        before: Time,
    ) -> Result<bool, MediaError> {
        let _ = (path, stream, after, before);
        Err(MediaError::Unsupported(format!(
            "{} does not read picture times",
            self.name()
        )))
    }
    /// This provider's encoder candidates for `video` in preference order, each verified by
    /// opening it and encoding a test picture. Providers that don't encode report none.
    fn probe_encoder(
        &self,
        video: &crate::VideoEncoding,
        prefs: &crate::EncodePreferences,
    ) -> crate::EncoderProbe {
        let _ = (video, prefs);
        crate::EncoderProbe::default()
    }
    /// Opens a writer for `spec` at `path`, using the first candidate that
    /// [`MediaProvider::probe_encoder`] verified. Never substitutes another format.
    fn create_writer(
        &self,
        path: &Path,
        spec: &crate::WriterSpec,
        prefs: &crate::EncodePreferences,
    ) -> Result<Box<dyn crate::MediaWriter>, MediaError> {
        let _ = (path, spec, prefs);
        Err(MediaError::Unsupported(format!(
            "{} does not write files",
            self.name()
        )))
    }
}

/// The providers available in this process, in preference order.
#[derive(Debug, Default, Clone)]
pub struct ProviderRegistry {
    providers: Vec<Arc<dyn MediaProvider>>,
}

impl ProviderRegistry {
    pub fn new() -> ProviderRegistry {
        ProviderRegistry::default()
    }

    pub fn register(&mut self, provider: Arc<dyn MediaProvider>) {
        self.providers.push(provider);
    }

    pub fn providers(&self) -> &[Arc<dyn MediaProvider>] {
        &self.providers
    }

    /// Probes with each provider in order and returns the first success. If all fail, returns
    /// the first provider's error, which is usually the most informative.
    pub fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
        self.first_ok(|p| p.probe(path))
    }

    pub fn open_video(
        &self,
        path: &Path,
        stream: u32,
        prefs: &DecodePreferences,
    ) -> Result<Box<dyn VideoSession>, MediaError> {
        self.first_ok(|p| p.open_video(path, stream, prefs))
    }

    pub fn open_audio(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.first_ok(|p| p.open_audio(path, stream, format))
    }

    /// See [`MediaProvider::open_audio_with`].
    pub fn open_audio_with(
        &self,
        path: &Path,
        stream: u32,
        format: AudioFormat,
        damage: DamagePolicy,
    ) -> Result<Box<dyn AudioSession>, MediaError> {
        self.first_ok(|p| p.open_audio_with(path, stream, format, damage))
    }

    /// See [`MediaProvider::stream_times`]. Providers that don't support it are skipped.
    pub fn stream_times(&self, path: &Path, stream: u32) -> Result<StreamTimes, MediaError> {
        self.first_supported(|p| p.stream_times(path, stream))
    }

    /// See [`MediaProvider::frame_times`]. Providers that don't support it are skipped, and
    /// none is asked once `control` is cancelled.
    pub fn frame_times(
        &self,
        path: &Path,
        stream: u32,
        control: &DecodeControl,
    ) -> Result<FrameTimes, MediaError> {
        let times = self.first_supported(|p| {
            control.check()?;
            p.frame_times(path, stream, control)
        });
        // Whatever the first provider said, being cancelled is why there is no answer.
        times.map_err(|e| control.check().err().unwrap_or(e))
    }

    /// See [`MediaProvider::is_gap`]. Providers that don't support it are skipped.
    pub fn is_gap(
        &self,
        path: &Path,
        stream: u32,
        after: Time,
        before: Time,
    ) -> Result<bool, MediaError> {
        self.first_supported(|p| p.is_gap(path, stream, after, before))
    }

    /// The first success. If all fail, the first error, except that a provider that tried
    /// explains more than one without the feature.
    fn first_supported<T>(
        &self,
        f: impl Fn(&dyn MediaProvider) -> Result<T, MediaError>,
    ) -> Result<T, MediaError> {
        let unsupported = |e: &MediaError| matches!(e, MediaError::Unsupported(_));
        let mut first_err: Option<MediaError> = None;
        for p in &self.providers {
            match f(p.as_ref()) {
                Ok(t) => return Ok(t),
                Err(e) => {
                    if first_err
                        .as_ref()
                        .is_none_or(|old| unsupported(old) && !unsupported(&e))
                    {
                        first_err = Some(e);
                    }
                }
            }
        }
        Err(first_err
            .unwrap_or_else(|| MediaError::Unsupported("no media providers registered".into())))
    }

    fn first_ok<T>(
        &self,
        mut f: impl FnMut(&dyn MediaProvider) -> Result<T, MediaError>,
    ) -> Result<T, MediaError> {
        let mut first_err = None;
        for p in &self.providers {
            match f(p.as_ref()) {
                Ok(v) => return Ok(v),
                Err(e) => {
                    first_err.get_or_insert(e);
                }
            }
        }
        Err(first_err
            .unwrap_or_else(|| MediaError::Unsupported("no media providers registered".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug)]
    struct Fake {
        name: &'static str,
        accepts: &'static str,
    }

    impl MediaProvider for Fake {
        fn name(&self) -> &'static str {
            self.name
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, path: &Path) -> Result<SourceDescription, MediaError> {
            if path.extension().is_some_and(|e| e == self.accepts) {
                Ok(SourceDescription {
                    path: path.into(),
                    container: self.accepts.into(),
                    photo: false,
                    duration: None,
                    streams: vec![],
                    tags: BTreeMap::new(),
                    probed_by: self.name.into(),
                })
            } else {
                Err(MediaError::Unsupported(format!(
                    "{} rejects {}",
                    self.name,
                    path.display()
                )))
            }
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("no audio".into()))
        }
    }

    #[test]
    fn the_nearer_keyframe_is_the_one_before_on_a_tie() {
        let at = Time::from_secs_int;
        let around = |before: Option<i64>, after: Option<i64>| Keyframes {
            before: before.map(at),
            after: after.map(at),
        };
        for (before, after, want) in [
            (Some(0), Some(4), Some(0)),
            (Some(0), Some(3), Some(3)),
            (Some(2), None, Some(2)),
            (None, Some(9), Some(9)),
            (None, None, None),
        ] {
            assert_eq!(around(before, after).nearest(at(2)), want.map(at));
        }
    }

    #[test]
    fn registry_tries_providers_in_order() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Fake {
            name: "a",
            accepts: "mov",
        }));
        reg.register(Arc::new(Fake {
            name: "b",
            accepts: "mxf",
        }));
        assert_eq!(reg.probe(Path::new("x.mov")).unwrap().probed_by, "a");
        assert_eq!(reg.probe(Path::new("x.mxf")).unwrap().probed_by, "b");
        let err = reg.probe(Path::new("x.avi")).unwrap_err().to_string();
        assert!(err.contains("a rejects"), "{err}");
    }

    #[derive(Debug)]
    struct Timed;

    impl MediaProvider for Timed {
        fn name(&self) -> &'static str {
            "timed"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, _: &Path) -> Result<SourceDescription, MediaError> {
            Err(MediaError::Unsupported("no probe".into()))
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Err(MediaError::Unsupported("no audio".into()))
        }
        fn stream_times(&self, path: &Path, _: u32) -> Result<StreamTimes, MediaError> {
            if path.exists() {
                return Ok(StreamTimes {
                    first: Time::ZERO,
                    last: Time::from_secs_int(2),
                    last_duration: Some(Time::from_secs_int(1)),
                    cut_off: false,
                });
            }
            Err(MediaError::NotFound(path.into()))
        }
        fn frame_times(
            &self,
            _: &Path,
            _: u32,
            control: &DecodeControl,
        ) -> Result<FrameTimes, MediaError> {
            control.check()?;
            FrameTimes::new(fc_core::TimeBase::new(1, 10), vec![0, 3, 4], None)
                .ok_or_else(|| MediaError::Unsupported("no times".into()))
        }
        fn is_gap(&self, _: &Path, _: u32, after: Time, _: Time) -> Result<bool, MediaError> {
            Ok(after == Time::ZERO)
        }
    }

    #[test]
    fn gaps_are_told_by_providers_that_know() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Fake {
            name: "a",
            accepts: "mov",
        }));
        let (path, one) = (Path::new("x.mov"), Time::from_secs_int(1));
        let err = reg.is_gap(path, 0, Time::ZERO, one).unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)), "{err}");
        reg.register(Arc::new(Timed));
        assert!(reg.is_gap(path, 0, Time::ZERO, one).unwrap());
        assert!(!reg.is_gap(path, 0, one, one + one).unwrap());
    }

    #[test]
    fn frame_times_skip_providers_without_the_feature_and_stop_when_cancelled() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Fake {
            name: "a",
            accepts: "mov",
        }));
        let read =
            |reg: &ProviderRegistry, c: &DecodeControl| reg.frame_times(Path::new("x.mov"), 0, c);
        let err = read(&reg, &DecodeControl::none()).unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)), "{err}");
        reg.register(Arc::new(Timed));
        assert_eq!(read(&reg, &DecodeControl::none()).unwrap().len(), 3);
        let g = Arc::new(AtomicU64::new(0));
        let c = DecodeControl::current(&g);
        g.fetch_add(1, Ordering::AcqRel);
        assert!(read(&reg, &c).unwrap_err().is_cancelled());
    }

    #[test]
    fn stream_times_skip_providers_without_the_feature() {
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Fake {
            name: "a",
            accepts: "mov",
        }));
        let err = reg.stream_times(Path::new("x.mov"), 0).unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)), "{err}");
        reg.register(Arc::new(Timed));
        let here = std::env::current_dir().unwrap();
        let t = reg.stream_times(&here, 0).unwrap();
        assert_eq!(t.last, Time::from_secs_int(2));
        // The provider that tried explains the failure, not the one without the feature.
        let err = reg
            .stream_times(Path::new("missing-file.mov"), 0)
            .unwrap_err();
        assert!(matches!(err, MediaError::NotFound(_)), "{err}");
    }

    #[test]
    fn a_file_may_leave_out_as_many_pictures_as_are_stored_ahead() {
        let f = |n| fc_core::FrameRate::FPS_24.time_of_frame(n);
        for (declared, cut_off) in [(5, false), (10, false), (26, false), (27, true)] {
            assert_eq!(StreamTimes::is_cut_off(f(10), f(1), f(declared)), cut_off);
        }
    }

    #[test]
    fn a_last_picture_of_no_length_lasts_a_usual_one() {
        let ms = |n| Time::from_ticks(n, fc_core::TimeBase::new(1, 1000));
        let length = |said: Option<i64>, usual: Option<i64>| {
            let times = StreamTimes {
                first: Time::ZERO,
                last: ms(960),
                last_duration: said.map(ms),
                cut_off: false,
            };
            times.last_length(usual.map(ms))
        };
        for (said, usual, shown) in [
            (Some(40), Some(40), Some(40)),
            (Some(5000), Some(40), Some(5000)),
            (Some(20), Some(40), Some(20)),
            (Some(15), Some(40), Some(40)),
            // Pictures that change every few seconds.
            (Some(16), Some(3000), Some(16)),
            (Some(1), Some(3000), Some(3000)),
            (Some(0), Some(40), Some(40)),
            (None, Some(40), Some(40)),
            (Some(1), None, Some(1)),
            (Some(0), None, None),
            (None, None, None),
        ] {
            assert_eq!(length(said, usual), shown.map(ms), "{said:?} of {usual:?}");
        }
    }

    /// Opens silent audio, and with `reports` keeps the promise to report damage.
    #[derive(Debug)]
    struct Sound {
        reports: bool,
    }

    #[derive(Debug)]
    struct Silence;

    impl AudioSession for Silence {
        fn format(&self) -> AudioFormat {
            AudioFormat::STEREO_48K
        }
        fn seek(&mut self, _: Time) -> Result<(), MediaError> {
            Ok(())
        }
        fn next_block(&mut self) -> Result<Option<crate::AudioBlock>, MediaError> {
            Ok(None)
        }
    }

    impl MediaProvider for Sound {
        fn name(&self) -> &'static str {
            "sound"
        }
        fn version(&self) -> String {
            "1".into()
        }
        fn probe(&self, _: &Path) -> Result<SourceDescription, MediaError> {
            Err(MediaError::Unsupported("no probe".into()))
        }
        fn open_video(
            &self,
            _: &Path,
            _: u32,
            _: &DecodePreferences,
        ) -> Result<Box<dyn VideoSession>, MediaError> {
            Err(MediaError::Unsupported("no video".into()))
        }
        fn open_audio(
            &self,
            _: &Path,
            _: u32,
            _: AudioFormat,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            Ok(Box::new(Silence))
        }
        fn open_audio_with(
            &self,
            path: &Path,
            stream: u32,
            format: AudioFormat,
            damage: DamagePolicy,
        ) -> Result<Box<dyn AudioSession>, MediaError> {
            if damage == DamagePolicy::Report && !self.reports {
                return Err(MediaError::Unsupported("tolerates damage only".into()));
            }
            self.open_audio(path, stream, format)
        }
    }

    #[test]
    fn a_provider_that_cant_report_damage_is_never_used_as_if_it_did() {
        assert_eq!(DecodePreferences::default().damage, DamagePolicy::Tolerate);
        let mut reg = ProviderRegistry::new();
        reg.register(Arc::new(Sound { reports: false }));
        let open = |reg: &ProviderRegistry, damage| {
            reg.open_audio_with(Path::new("x"), 0, AudioFormat::STEREO_48K, damage)
        };
        assert!(open(&reg, DamagePolicy::Tolerate).is_ok());
        let err = open(&reg, DamagePolicy::Report).unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)), "{err}");
        // The registry goes on to one that can.
        reg.register(Arc::new(Sound { reports: true }));
        assert!(open(&reg, DamagePolicy::Report).is_ok());
        // The default opens like `open_audio` and refuses the rest.
        let fake = Fake {
            name: "a",
            accepts: "mov",
        };
        let err = fake
            .open_audio_with(
                Path::new("x"),
                0,
                AudioFormat::STEREO_48K,
                DamagePolicy::Report,
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not report damaged sound"), "{err}");
    }

    #[test]
    fn damage_names_the_stream_and_the_time() {
        let e = MediaError::Damaged {
            stream: 1,
            at: Time::from_secs_int(2),
            kind: crate::DamageKind::Undecodable,
            detail: "invalid data".into(),
        };
        assert!(e.is_damage() && !e.is_cancelled());
        assert_eq!(
            e.to_string(),
            "stream 1 is damaged at 2.000000s: a packet can't be decoded (invalid data)"
        );
    }

    #[test]
    fn controls_cancel_once_the_generation_moves_on() {
        assert!(DecodeControl::none().check().is_ok());
        let g = Arc::new(AtomicU64::new(7));
        let c = DecodeControl::current(&g);
        let copy = c.clone();
        assert!(c.check().is_ok());
        g.fetch_add(1, Ordering::AcqRel);
        assert!(c.is_cancelled() && copy.is_cancelled());
        let e = c.check().unwrap_err();
        assert!(e.is_cancelled(), "{e}");
        assert!(!MediaError::Unsupported("x".into()).is_cancelled());
        // Work started now isn't cancelled by what happened before.
        assert!(!DecodeControl::current(&g).is_cancelled());
    }

    #[test]
    fn empty_registry_reports_clearly() {
        let err = ProviderRegistry::new()
            .probe(Path::new("x.mov"))
            .unwrap_err();
        assert!(matches!(err, MediaError::Unsupported(_)));
    }
}
