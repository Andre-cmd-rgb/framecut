//! The export loop.
//!
//! Two threads share the work so the GPU and the encoder overlap: the export thread decodes
//! each original frame, renders it and mixes its sound; an encode thread converts and
//! encodes it. A bounded queue of three pictures between them keeps memory flat (a 4K
//! 16-bit picture is 66 MB) and makes the faster side wait for the slower one instead of
//! spinning. Nothing polls: both sides block on the queue.

use std::collections::HashSet;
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
use crate::{CancelToken, ExportContext, ExportError, ExportJob, FrameRenderer, Preset, export_threads};

/// Progress, sent while an export runs.
#[derive(Debug, Clone)]
pub enum ExportEvent {
    /// The output file is open and frames are about to render.
    Started { frames: u64, encoder: EncoderInfo, pixel_format: String },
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
    let stem = output.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "export".into());
    let ext = output.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_file_name(format!("{stem}.framecut-partial.{ext}"))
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
                        let r = writer.write_video(pts, Rgba16Picture { width: size.0, height: size.1, pixels: &pixels });
                        let _ = back_tx.send(pixels);
                        r
                    }
                    Msg::Audio(samples) => writer.write_audio(&samples),
                    Msg::Abort => return (Err(MediaError::Unsupported("aborted".into())), busy, Duration::ZERO),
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
    let output = std::path::absolute(&job.output).unwrap_or_else(|_| job.output.clone());
    for m in media {
        let src = ctx.resolver.original(m).ok_or(ExportError::MediaOffline(m))?;
        if !src.path.exists() {
            return Err(ExportError::MediaOffline(m));
        }
        let same = match (std::fs::canonicalize(&src.path), std::fs::canonicalize(&output)) {
            (Ok(a), Ok(b)) => a == b,
            _ => std::path::absolute(&src.path).is_ok_and(|a| a == output),
        };
        if same {
            return Err(ExportError::WouldOverwriteSource(job.output.clone()));
        }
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
        return Err(ExportError::PresetUnavailable { preset: job.preset.label(), reason: probe.unavailable_reason() });
    }

    let temp = temp_path(&job.output);
    let _ = std::fs::remove_file(&temp);
    if let Some(dir) = job.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|source| ExportError::Io { path: dir.to_path_buf(), source })?;
    }
    let mut guard = TempFile(Some(temp.clone()));
    let writer = ctx.providers.create_writer(&temp, &spec, &prefs)?;
    let info = writer.info().clone();
    send(events, ExportEvent::Started { frames: count, encoder: info.video_encoder.clone(), pixel_format: info.pixel_format.clone() });

    let size = job.preset.size();
    let enc = spawn_encoder(writer, size);
    let result = render_frames(job, ctx, renderer, events, cancel, &enc, first, count, started, threads);
    let (times, sources) = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = enc.tx.send(Msg::Abort);
            drop(enc.tx);
            let (r, _, _) = enc.handle.join().unwrap_or((Ok(WriteSummary::default()), Duration::ZERO, Duration::ZERO));
            // An encoder error explains a failed send better than the send does.
            return Err(match (e, r) {
                (ExportError::Cancelled, _) => ExportError::Cancelled,
                (_, Err(we)) if !matches!(&we, MediaError::Unsupported(m) if m == "aborted") => ExportError::Write(we),
                (e, _) => e,
            });
        }
    };
    send(events, ExportEvent::Validating);
    drop(enc.tx);
    let (summary, encode_time, finish_time) = enc.handle.join().map_err(|_| ExportError::Render("encode thread panicked".into()))?;
    let summary = summary?;
    let mut times = StageTimes { encode: encode_time, finish: finish_time, ..times };
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }

    let t = Instant::now();
    let validation = validate(&temp, &ctx.providers, &spec, count).map_err(ExportError::Validation)?;
    times.validate = t.elapsed();
    std::fs::rename(&temp, &job.output).map_err(|source| ExportError::Io { path: job.output.clone(), source })?;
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
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let (w, h) = job.preset.size();
    let format = AudioFormat::STEREO_48K;
    let sr = format.sample_rate;
    let device = renderer.device();
    let decode_prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: threads,
        keep_on_gpu: device.is_some(),
        device,
        // One frame is rendered at a time, plus the cursor's look-ahead.
        frames_held: 2,
    };
    let mut sources = Sources::new(2);
    let mut mixer = TimelineAudio::new(ctx.providers.clone(), true);
    let luts = LutCache::default();
    let mut times = StageTimes::default();
    let mut audio = Vec::new();
    let mut buffers = 0usize;
    let mut last_progress = Instant::now();
    let range_start = rate.time_of_frame(first);

    for i in 0..count as i64 {
        if cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        // A picture buffer: a returned one, a new one while fewer than four exist, or wait.
        let mut buf = match enc.back.try_recv() {
            Ok(b) => b,
            Err(TryRecvError::Empty) if buffers < 4 => {
                buffers += 1;
                Vec::new()
            }
            Err(_) => {
                let t = Instant::now();
                let b = enc.back.recv().map_err(|_| ExportError::Render("encode thread stopped".into()))?;
                times.waiting_for_encoder += t.elapsed();
                b
            }
        };

        let moment = seq.at(rate.time_of_frame(first + i));
        match moment.video.first() {
            // Gaps are black.
            None => fill_black(&mut buf, w, h),
            Some(layer) => {
                let src = ctx.resolver.original(layer.media).ok_or(ExportError::MediaOffline(layer.media))?;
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
                let decode_err = |e: MediaError| ExportError::Decode { path: src.path.clone(), message: e.to_string() };
                let cursor = sources.get(&ctx.providers, &src.path, src.stream, &decode_prefs).map_err(decode_err)?;
                let at = src.start + layer.source_time;
                let frame = cursor.frame_at(at).map_err(decode_err)?.ok_or_else(|| ExportError::Decode {
                    path: src.path.clone(),
                    message: format!("no frame at {at}"),
                })?;
                sources.note(&src.path);
                times.decode += t.elapsed();
                let t = Instant::now();
                renderer.render(&frame, &look, w, h, &mut buf).map_err(ExportError::Render)?;
                times.render += t.elapsed();
                if buf.len() != (w * h * 4) as usize {
                    return Err(ExportError::Render(format!("renderer returned {} values for {w}x{h}", buf.len())));
                }
            }
        }

        let t = Instant::now();
        let sent = enc.tx.send(Msg::Video(rate.time_of_frame(i), buf));
        times.waiting_for_encoder += t.elapsed();
        if sent.is_err() {
            return Err(ExportError::Render("encode thread stopped".into()));
        }

        // This frame's sound: exact sample positions from rational frame times.
        let t = Instant::now();
        let (s0, s1) = (sample_at(rate, sr, i), sample_at(rate, sr, i + 1));
        let start = range_start + Time::from_seconds(Rational::new(s0, sr as i64));
        let len = Time::from_seconds(Rational::new(s1 - s0, sr as i64));
        mixer.render(seq, ctx.resolver.as_ref(), format, start, len, &mut audio);
        times.audio += t.elapsed();
        if enc.tx.send(Msg::Audio(audio.clone())).is_err() {
            return Err(ExportError::Render("encode thread stopped".into()));
        }

        let done = i as u64 + 1;
        if done == count || last_progress.elapsed() >= Duration::from_millis(250) {
            last_progress = Instant::now();
            let elapsed = started.elapsed();
            send(
                events,
                ExportEvent::Progress(ExportProgress {
                    frames_done: done,
                    frames_total: count,
                    elapsed,
                    speed: rate.time_of_frame(done as i64).as_secs_f64() / elapsed.as_secs_f64().max(1e-9),
                }),
            );
        }
    }
    if mixer.decode_errors > 0 {
        return Err(ExportError::Decode { path: PathBuf::new(), message: format!("{} audio decode errors", mixer.decode_errors) });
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
        ExportHandle { events, cancel, thread }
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
        self.thread.join().unwrap_or_else(|_| Err(ExportError::Render("export thread panicked".into())))
    }
}
