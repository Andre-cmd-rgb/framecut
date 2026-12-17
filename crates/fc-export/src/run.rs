//! The export loop.
//!
//! Two threads share the work so the GPU and the encoder overlap: the export thread decodes
//! each original frame, renders it and mixes its sound; an encode thread converts and
//! encodes it. A bounded queue of three pictures between them keeps memory flat (a 4K
//! 16-bit picture is 66 MB) and makes the faster side wait for the slower one instead of
//! spinning. Nothing polls: both sides block on the queue.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fc_core::{MediaId, Rational, Time};
use fc_media::{
    AudioFormat, DecodePreferences, EncoderInfo, HardwarePreference, MediaError, MediaWriter,
    Rgba16Picture, WriteSummary,
};
use fc_playback::TimelineAudio;
use fc_playback::grade::{GradeParams, LutCache};
use fc_render::{OutputEncoding, RenderLook};

use crate::cursor::Sources;
use crate::job::sample_at;
use crate::validate::{Validation, validate};
use crate::{
    CancelToken, ExportContext, ExportError, ExportJob, FrameRenderer, Preset, export_threads,
};

/// Progress, sent while an export runs.
#[derive(Debug, Clone)]
pub enum ExportEvent {
    /// The output file is open and frames are about to render.
    Started {
        frames: u64,
        encoder: EncoderInfo,
        pixel_format: String,
    },
    Progress(ExportProgress),
    /// All frames are encoded; the file is being finished and checked.
    Validating,
    /// Sent by [`ExportHandle`] when the job ends.
    Finished(Box<ExportReport>),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportProgress {
    pub frames_done: u64,
    pub frames_total: u64,
    pub elapsed: Duration,
    /// Output seconds per wall-clock second so far.
    pub speed: f64,
}

/// Where the time went. Decode, render and audio run on the export thread; conversion and
/// encoding on the encode thread, in parallel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageTimes {
    pub decode: Duration,
    pub render: Duration,
    pub audio: Duration,
    /// The export thread waited for the encode thread (it was the slower side).
    pub waiting_for_encoder: Duration,
    /// Color conversion, encoding and muxing on the encode thread.
    pub encode: Duration,
    /// Flushing encoders, writing the index and moving it to the front.
    pub finish: Duration,
    pub validate: Duration,
}

/// A finished export.
#[derive(Debug, Clone)]
pub struct ExportReport {
    pub output: PathBuf,
    pub preset: Preset,
    pub frames: u64,
    pub duration: Time,
    pub encoder: EncoderInfo,
    /// The encoder's input layout.
    pub pixel_format: String,
    /// How each source was decoded.
    pub decode: Vec<String>,
    pub renderer: String,
    pub threads: u16,
    pub bytes: u64,
    pub wall: Duration,
    /// Output seconds per wall-clock second: 2.0 is twice real time.
    pub speed: f64,
    pub times: StageTimes,
    pub validation: Validation,
}

/// The temporary file an export writes before validation, next to the output so the final
/// rename never crosses volumes.
pub fn temp_path(output: &Path) -> PathBuf {
    let mut name = output
        .file_stem()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| "export".into());
    name.push(".framecut-partial");
    // No trailing dot without an extension: Windows drops it, so the name would change.
    if let Some(ext) = output.extension() {
        name.push(".");
        name.push(ext);
    }
    output.with_file_name(name)
}

/// Whether two paths name the same file. Both are made absolute; when both exist they are
/// compared after resolving links (and, on case-insensitive file systems, case).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        // One of them doesn't exist, so they can only match by name.
        _ => match (std::path::absolute(a), std::path::absolute(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        },
    }
}

/// Deletes the temporary file unless the export published it.
struct TempFile(Option<PathBuf>);

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

enum Msg {
    Video(Time, Vec<u16>),
    Audio(Vec<f32>),
    /// Stop without finishing the file.
    Abort,
}

struct EncodeThread {
    tx: SyncSender<Msg>,
    back: Receiver<Vec<u16>>,
    handle: JoinHandle<(Result<WriteSummary, MediaError>, Duration, Duration)>,
}

fn spawn_encoder(mut writer: Box<dyn MediaWriter>, size: (u32, u32)) -> EncodeThread {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Msg>(3);
    let (back_tx, back) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("framecut-export-encode".into())
        .spawn(move || {
            let mut busy = Duration::ZERO;
            for msg in rx {
                let t = Instant::now();
                let r = match msg {
                    Msg::Video(pts, pixels) => {
                        let r = writer.write_video(
                            pts,
                            Rgba16Picture {
                                width: size.0,
                                height: size.1,
                                pixels: &pixels,
                            },
                        );
                        let _ = back_tx.send(pixels);
                        r
                    }
                    Msg::Audio(samples) => writer.write_audio(&samples),
                    Msg::Abort => {
                        return (
                            Err(MediaError::Unsupported("aborted".into())),
                            busy,
                            Duration::ZERO,
                        );
                    }
                };
                busy += t.elapsed();
                if let Err(e) = r {
                    return (Err(e), busy, Duration::ZERO);
                }
            }
            let t = Instant::now();
            let r = writer.finish();
            (r, busy, t.elapsed())
        })
        .expect("spawn encode thread");
    EncodeThread { tx, back, handle }
}

fn send(events: Option<&Sender<ExportEvent>>, e: ExportEvent) {
    if let Some(tx) = events {
        let _ = tx.send(e);
    }
}

fn fill_black(buf: &mut Vec<u16>, w: u32, h: u32) {
    buf.clear();
    buf.extend(std::iter::repeat_n([0u16, 0, 0, 65535], (w * h) as usize).flatten());
}

/// Checks the job before any file is created: frames to export, every original online, the
/// output path free and not a source.
fn preflight(job: &ExportJob, ctx: &ExportContext) -> Result<(i64, u64), ExportError> {
    let (first, count) = job.frames();
    if count == 0 {
        return Err(ExportError::EmptyRange);
    }
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let mut media: Vec<MediaId> = Vec::new();
    let mut seen = HashSet::new();
    for i in first..first + count as i64 {
        if let Some(layer) = seq.at(rate.time_of_frame(i)).video.first()
            && seen.insert(layer.media)
        {
            media.push(layer.media);
        }
    }
    let range = rate.time_of_frame(first)..rate.time_of_frame(first + count as i64);
    for part in seq.audible(range) {
        if seen.insert(part.media) {
            media.push(part.media);
        }
    }
    // The export writes (and first deletes) the temporary file, then replaces the output:
    // neither may be a file the edit reads.
    let temp = temp_path(&job.output);
    for m in media {
        let src = ctx
            .resolver
            .original(m)
            .ok_or(ExportError::MediaOffline(m))?;
        if !src.path.exists() {
            return Err(ExportError::MediaOffline(m));
        }
        if same_file(&src.path, &job.output) {
            return Err(ExportError::WouldOverwriteSource(job.output.clone()));
        }
        if same_file(&src.path, &temp) {
            return Err(ExportError::WouldOverwriteSource(temp));
        }
    }
    if job.output.is_dir() {
        return Err(ExportError::Io {
            path: job.output.clone(),
            source: std::io::Error::other("a folder is in the way"),
        });
    }
    if job.output.exists() && !job.overwrite {
        return Err(ExportError::OutputExists(job.output.clone()));
    }
    Ok((first, count))
}

/// Runs `job` on this thread: renders every frame from the originals with `renderer`,
/// encodes, validates the file and moves it to `job.output`. On any failure or
/// cancellation the partial file is deleted and nothing appears at the output path.
pub fn export(
    job: &ExportJob,
    ctx: &ExportContext,
    renderer: &mut dyn FrameRenderer,
    events: Option<&Sender<ExportEvent>>,
    cancel: &CancelToken,
) -> Result<ExportReport, ExportError> {
    let started = Instant::now();
    let (first, count) = preflight(job, ctx)?;
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let spec = job.preset.writer_spec(rate);
    let prefs = ctx.encode_preferences();
    let threads = export_threads(&ctx.profile);

    let probe = ctx.providers.probe_encoder(&spec.video, &prefs);
    if !probe.is_available() {
        return Err(ExportError::PresetUnavailable {
            preset: job.preset.label(),
            reason: probe.unavailable_reason(),
        });
    }

    let temp = temp_path(&job.output);
    let _ = std::fs::remove_file(&temp);
    if let Some(dir) = job.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|source| ExportError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    }
    let mut guard = TempFile(Some(temp.clone()));
    let writer = ctx.providers.create_writer(&temp, &spec, &prefs)?;
    let info = writer.info().clone();
    send(
        events,
        ExportEvent::Started {
            frames: count,
            encoder: info.video_encoder.clone(),
            pixel_format: info.pixel_format.clone(),
        },
    );

    let size = job.preset.size();
    let enc = spawn_encoder(writer, size);
    let result = render_frames(
        job, ctx, renderer, events, cancel, &enc, first, count, started, threads,
    );
    let (times, sources) = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = enc.tx.send(Msg::Abort);
            drop(enc.tx);
            let (r, _, _) = enc.handle.join().unwrap_or((
                Ok(WriteSummary::default()),
                Duration::ZERO,
                Duration::ZERO,
            ));
            // An encoder error explains a failed send better than the send does.
            return Err(match (e, r) {
                (ExportError::Cancelled, _) => ExportError::Cancelled,
                (_, Err(we)) if !matches!(&we, MediaError::Unsupported(m) if m == "aborted") => {
                    ExportError::Write(we)
                }
                (e, _) => e,
            });
        }
    };
    send(events, ExportEvent::Validating);
    drop(enc.tx);
    let (summary, encode_time, finish_time) = enc
        .handle
        .join()
        .map_err(|_| ExportError::Render("encode thread panicked".into()))?;
    let summary = summary?;
    let mut times = StageTimes {
        encode: encode_time,
        finish: finish_time,
        ..times
    };
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }

    let t = Instant::now();
    let validation =
        validate(&temp, &ctx.providers, &spec, count).map_err(ExportError::Validation)?;
    times.validate = t.elapsed();
    // Something may have appeared at the output while the export ran; renaming replaces it
    // silently, so look again.
    if !job.overwrite && job.output.exists() {
        return Err(ExportError::OutputExists(job.output.clone()));
    }
    std::fs::rename(&temp, &job.output).map_err(|source| ExportError::Io {
        path: job.output.clone(),
        source,
    })?;
    guard.0 = None;

    let wall = started.elapsed();
    let duration = rate.time_of_frame(count as i64);
    Ok(ExportReport {
        output: job.output.clone(),
        preset: job.preset,
        frames: count,
        duration,
        encoder: info.video_encoder,
        pixel_format: info.pixel_format,
        decode: sources,
        renderer: renderer.describe(),
        threads,
        bytes: summary.bytes,
        wall,
        speed: duration.as_secs_f64() / wall.as_secs_f64().max(1e-9),
        times,
        validation,
    })
}

/// Sends finished pictures and their sound to the encode thread, in output order.
struct Emitter<'a> {
    job: &'a ExportJob,
    ctx: &'a ExportContext,
    enc: &'a EncodeThread,
    events: Option<&'a Sender<ExportEvent>>,
    mixer: TimelineAudio,
    /// The file's sound format; `None` writes no sound.
    audio_format: Option<AudioFormat>,
    audio: Vec<f32>,
    buffers: usize,
    first: i64,
    count: u64,
    started: Instant,
    last_progress: Instant,
}

impl Emitter<'_> {
    /// A picture buffer: a returned one, a new one while fewer than four exist, or wait for
    /// the encode thread to return one.
    fn buffer(&mut self, times: &mut StageTimes) -> Result<Vec<u16>, ExportError> {
        match self.enc.back.try_recv() {
            Ok(b) => Ok(b),
            Err(TryRecvError::Empty) if self.buffers < 4 => {
                self.buffers += 1;
                Ok(Vec::new())
            }
            Err(_) => {
                let t = Instant::now();
                let b = self
                    .enc
                    .back
                    .recv()
                    .map_err(|_| ExportError::Render("encode thread stopped".into()))?;
                times.waiting_for_encoder += t.elapsed();
                Ok(b)
            }
        }
    }

    /// Sends output frame `i` and its sound.
    fn emit(
        &mut self,
        i: i64,
        picture: Vec<u16>,
        times: &mut StageTimes,
    ) -> Result<(), ExportError> {
        let seq = &self.job.sequence;
        let rate = seq.frame_rate();
        let t = Instant::now();
        let sent = self.enc.tx.send(Msg::Video(rate.time_of_frame(i), picture));
        times.waiting_for_encoder += t.elapsed();
        if sent.is_err() {
            return Err(ExportError::Render("encode thread stopped".into()));
        }

        // This frame's sound, in the file's audio format: exact sample positions from
        // rational frame times.
        if let Some(format) = self.audio_format {
            let t = Instant::now();
            let sr = format.sample_rate;
            let (s0, s1) = (sample_at(rate, sr, i), sample_at(rate, sr, i + 1));
            let start =
                rate.time_of_frame(self.first) + Time::from_seconds(Rational::new(s0, sr as i64));
            let len = Time::from_seconds(Rational::new(s1 - s0, sr as i64));
            self.mixer.render(
                seq,
                self.ctx.resolver.as_ref(),
                format,
                start,
                len,
                &mut self.audio,
            );
            times.audio += t.elapsed();
            if self.enc.tx.send(Msg::Audio(self.audio.clone())).is_err() {
                return Err(ExportError::Render("encode thread stopped".into()));
            }
        }

        let done = i as u64 + 1;
        if done == self.count || self.last_progress.elapsed() >= Duration::from_millis(250) {
            self.last_progress = Instant::now();
            let elapsed = self.started.elapsed();
            send(
                self.events,
                ExportEvent::Progress(ExportProgress {
                    frames_done: done,
                    frames_total: self.count,
                    elapsed,
                    speed: rate.time_of_frame(done as i64).as_secs_f64()
                        / elapsed.as_secs_f64().max(1e-9),
                }),
            );
        }
        Ok(())
    }
}

/// Reads the oldest picture in flight and emits it.
fn finish_one(
    renderer: &mut dyn FrameRenderer,
    pending: &mut VecDeque<i64>,
    out: &mut Emitter<'_>,
    times: &mut StageTimes,
    size: (u32, u32),
) -> Result<(), ExportError> {
    if pending.is_empty() {
        return Ok(());
    }
    let mut buf = out.buffer(times)?;
    let i = pending.pop_front().expect("a picture in flight");
    let t = Instant::now();
    renderer.finish(&mut buf).map_err(ExportError::Render)?;
    times.render += t.elapsed();
    if buf.len() != (size.0 * size.1 * 4) as usize {
        return Err(ExportError::Render(format!(
            "renderer returned {} values for {}x{}",
            buf.len(),
            size.0,
            size.1
        )));
    }
    out.emit(i, buf, times)
}

#[allow(clippy::too_many_arguments)]
fn render_frames(
    job: &ExportJob,
    ctx: &ExportContext,
    renderer: &mut dyn FrameRenderer,
    events: Option<&Sender<ExportEvent>>,
    cancel: &CancelToken,
    enc: &EncodeThread,
    first: i64,
    count: u64,
    started: Instant,
    threads: u16,
) -> Result<(StageTimes, Vec<String>), ExportError> {
    // Output frames started on the renderer and not yet emitted, oldest first.
    let mut pending = VecDeque::new();
    let result = render_all(
        job,
        ctx,
        renderer,
        events,
        cancel,
        enc,
        first,
        count,
        started,
        threads,
        &mut pending,
    );
    if result.is_err() {
        // Leave the renderer with nothing in flight, so it can be used again.
        let mut scratch = Vec::new();
        for _ in pending.drain(..) {
            let _ = renderer.finish(&mut scratch);
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn render_all(
    job: &ExportJob,
    ctx: &ExportContext,
    renderer: &mut dyn FrameRenderer,
    events: Option<&Sender<ExportEvent>>,
    cancel: &CancelToken,
    enc: &EncodeThread,
    first: i64,
    count: u64,
    started: Instant,
    threads: u16,
    pending: &mut VecDeque<i64>,
) -> Result<(StageTimes, Vec<String>), ExportError> {
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let size = job.preset.size();
    let device = renderer.device();
    let depth = renderer.depth().max(1);
    let decode_prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: threads,
        keep_on_gpu: device.is_some(),
        device,
        // Pictures in flight on the renderer, plus the cursor's look-ahead.
        frames_held: depth as u16 + 1,
    };
    let mut sources = Sources::new(2);
    let luts = LutCache::default();
    let mut times = StageTimes::default();
    let mut out = Emitter {
        job,
        ctx,
        enc,
        events,
        mixer: TimelineAudio::new(ctx.providers.clone(), true),
        audio_format: job.preset.writer_spec(rate).audio.map(|a| a.format),
        audio: Vec::new(),
        buffers: 0,
        first,
        count,
        started,
        last_progress: Instant::now(),
    };
    for i in 0..count as i64 {
        if cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        let moment = seq.at(rate.time_of_frame(first + i));
        let Some(layer) = moment.video.first() else {
            // Gaps are black. Earlier pictures go out first to keep the order.
            while !pending.is_empty() {
                finish_one(renderer, pending, &mut out, &mut times, size)?;
            }
            let mut buf = out.buffer(&mut times)?;
            fill_black(&mut buf, size.0, size.1);
            out.emit(i, buf, &mut times)?;
            continue;
        };
        let src = ctx
            .resolver
            .original(layer.media)
            .ok_or(ExportError::MediaOffline(layer.media))?;
        let grade = seq
            .clip(layer.clip)
            .and_then(|c| GradeParams::from_operations(&c.operations))
            .map(|g| luts.settings(&g))
            .unwrap_or_default();
        let look = RenderLook {
            color: src.color.clone(),
            grade,
            rotation: src.rotation,
            pixel_aspect: src.pixel_aspect,
            output: OutputEncoding::Rec709,
        };
        let t = Instant::now();
        let decode_err = |e: MediaError| ExportError::Decode {
            path: src.path.clone(),
            message: e.to_string(),
        };
        let cursor = sources
            .get(&ctx.providers, &src.path, src.stream, &decode_prefs)
            .map_err(decode_err)?;
        let at = src.start + layer.source_time;
        let frame =
            cursor
                .frame_at(at)
                .map_err(decode_err)?
                .ok_or_else(|| ExportError::Decode {
                    path: src.path.clone(),
                    message: format!("no frame at {at}"),
                })?;
        sources.note(&src.path);
        times.decode += t.elapsed();

        let t = Instant::now();
        renderer
            .begin(&frame, &look, size.0, size.1)
            .map_err(ExportError::Render)?;
        times.render += t.elapsed();
        drop(frame);
        pending.push_back(i);
        if pending.len() >= depth {
            finish_one(renderer, pending, &mut out, &mut times, size)?;
        }
    }
    while !pending.is_empty() {
        finish_one(renderer, pending, &mut out, &mut times, size)?;
    }
    if out.mixer.decode_errors > 0 {
        return Err(ExportError::Decode {
            path: PathBuf::new(),
            message: format!("{} audio decode errors", out.mixer.decode_errors),
        });
    }
    Ok((times, std::mem::take(&mut sources.used)))
}

/// An export running on its own thread.
#[derive(Debug)]
pub struct ExportHandle {
    events: Receiver<ExportEvent>,
    cancel: CancelToken,
    thread: JoinHandle<Result<ExportReport, ExportError>>,
}

impl ExportHandle {
    /// Starts `job` on a new thread. `make_renderer` runs on that thread, so renderers that
    /// can't move between threads work. The last event is `Finished`, `Failed` or
    /// `Cancelled`.
    pub fn spawn<R, F>(job: ExportJob, ctx: ExportContext, make_renderer: F) -> ExportHandle
    where
        R: FrameRenderer,
        F: FnOnce() -> Result<R, String> + Send + 'static,
    {
        let (tx, events) = std::sync::mpsc::channel();
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let thread = std::thread::Builder::new()
            .name("framecut-export".into())
            .spawn(move || {
                let result = make_renderer()
                    .map_err(ExportError::Render)
                    .and_then(|mut r| export(&job, &ctx, &mut r, Some(&tx), &token));
                let _ = tx.send(match &result {
                    Ok(report) => ExportEvent::Finished(Box::new(report.clone())),
                    Err(ExportError::Cancelled) => ExportEvent::Cancelled,
                    Err(e) => ExportEvent::Failed(e.to_string()),
                });
                result
            })
            .expect("spawn export thread");
        ExportHandle {
            events,
            cancel,
            thread,
        }
    }

    pub fn events(&self) -> &Receiver<ExportEvent> {
        &self.events
    }

    /// Stops at the next frame and deletes the partial file.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Waits for the job to end.
    pub fn wait(self) -> Result<ExportReport, ExportError> {
        self.thread
            .join()
            .unwrap_or_else(|_| Err(ExportError::Render("export thread panicked".into())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_file_sits_next_to_the_output() {
        let out = Path::new("exports").join("film.mp4");
        assert_eq!(
            temp_path(&out),
            Path::new("exports").join("film.framecut-partial.mp4")
        );
        // No trailing dot without an extension (Windows would drop it).
        assert_eq!(
            temp_path(Path::new("film")),
            Path::new("film.framecut-partial")
        );
    }

    #[test]
    fn same_file_sees_through_spelling() {
        let dir = std::env::temp_dir().join(format!("framecut-same-file-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("a.mov");
        std::fs::write(&file, b"x").unwrap();
        assert!(same_file(&file, &dir.join("sub").join("..").join("a.mov")));
        assert!(!same_file(&file, &dir.join("b.mov")));
        // A file that doesn't exist yet matches only by name.
        assert!(same_file(&dir.join("new.mp4"), &dir.join("new.mp4")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
