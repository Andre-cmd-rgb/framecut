//! The export loop.
//!
//! Two threads share the work so the GPU and the encoder overlap: the export thread decodes
//! each original frame, renders it and mixes its sound; an encode thread converts and
//! encodes it. A bounded queue of three pictures between them keeps memory flat (a 4K
//! 16-bit picture is 66 MB) and makes the faster side wait for the slower one instead of
//! spinning. Nothing polls: both sides block on the queue. Before each picture both look at
//! the threads the export has by now ([`crate::ExportShare`]).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use fc_core::{ClipId, FrameRate, MediaId, Rational, Time};
use fc_media::{
    AudioFormat, DamagePolicy, DecodePath, DecodePreferences, EncodePreferences, EncoderInfo,
    HardwarePreference, MediaError, MediaWriter, ProviderRegistry, Rgba16Picture, VideoSession,
    VideoSessionInfo, WriteSummary, WriterTimes,
};
use fc_playback::TimelineAudio;
use fc_playback::plan::{
    CursorPool, Evaluator, FramePlan, Input, LookTable, PictureState, Program, Resolve, RunError,
    Slot, SourceEntry, Sources, TitleBindings, bind,
};
use fc_power::CompositionLimits;
use fc_titles::TitleCache;

use crate::coverage::{Span, coverage_gap};
use crate::files::{TempFile, file_name, publish_job, remove_temp, reserve_temp, sync_parent};
use crate::job::{Division, sample_at};
use crate::preflight::{Ready, clip_name, in_parallel, preflight, timeline_time};
use crate::validate::{Validation, validate};
use crate::{
    CancelToken, ExportContext, ExportError, ExportJob, ExportThreads, ExportWork, FrameRenderer,
    Preset, sweep_leftovers,
};

/// Progress, sent while an export runs.
#[derive(Debug, Clone)]
pub enum ExportEvent {
    /// The output file is open and frames are about to render.
    Started {
        frames: u64,
        encoder: EncoderInfo,
        pixel_format: String,
        /// What it does on the CPU.
        work: ExportWork,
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
    /// About how long the rest will take, at the pace of the last while. `None` until there is
    /// a pace to go by, a few seconds in.
    pub remaining: Option<Duration>,
}

/// Where the time went, summed over the export. Decode, render, readback and audio run on
/// the export thread; conversion and encoding on the encode thread, in parallel.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StageTimes {
    /// Waiting for decoded frames (opening and seeking decoders included).
    pub decode: Duration,
    /// Submitting frames to the renderer.
    pub render: Duration,
    /// Waiting for rendered pictures and copying them into memory.
    pub readback: Duration,
    /// Mixing the sound.
    pub audio: Duration,
    /// The export thread waited for the encode thread (it was the slower side).
    pub waiting_for_encoder: Duration,
    /// The encode thread's busy time: [`StageTimes::writer`]'s stages and any overhead.
    pub encode: Duration,
    /// The writer's breakdown of `encode`: preparing and converting pictures, submitting
    /// them, taking packets from the encoder, muxing, and sound.
    pub writer: WriterTimes,
    /// Flushing encoders, writing the index and moving it to the front, and writing the file
    /// through to the disk.
    pub finish: Duration,
    pub validate: Duration,
    /// From the start until the first picture was encoded: checks, opening the file,
    /// encoders and decoders, and the first frame through the whole pipeline.
    pub startup: Duration,
}

/// A finished export.
#[derive(Debug, Clone)]
pub struct ExportReport {
    /// Where the file is: [`ExportJob::output`], or the next free name after it
    /// ([`ExportJob::or_next_name`]).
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
    /// How CPU threads were shared between decoding and encoding when it started.
    pub threads: ExportThreads,
    /// Encoder options the writer set beyond the preset, for reports.
    pub encoder_options: Vec<(String, String)>,
    /// Problems that didn't stop the export, for example encoder options that were ignored.
    pub warnings: Vec<String>,
    pub bytes: u64,
    /// From the call to the published file, everything included.
    pub wall: Duration,
    /// Output seconds per wall-clock second over `wall`: 2.0 is twice real time.
    pub speed: f64,
    /// Output seconds per wall-clock second once the pipeline is full: between the
    /// encoding of the frame a tenth of the way in (at least the second one) and the last.
    /// `None` for exports too short to tell.
    pub steady_speed: Option<f64>,
    pub times: StageTimes,
    pub validation: Validation,
}

/// See [`ExportReport::steady_speed`]; `done` holds when each frame finished encoding.
fn steady_speed(rate: FrameRate, done: &[Instant]) -> Option<f64> {
    let n = done.len();
    let skip = (n / 10).max(1);
    if n < skip + 2 {
        return None;
    }
    let wall = done[n - 1].duration_since(done[skip]).as_secs_f64();
    let output = rate.time_of_frame((n - 1 - skip) as i64).as_secs_f64();
    (wall > 0.0).then(|| output / wall)
}

enum Msg {
    Video(Time, Vec<u16>),
    Audio(Vec<f32>),
    /// Stop without finishing the file.
    Abort,
}

/// What the encode thread reports when it ends.
struct Encoded {
    summary: Result<WriteSummary, MediaError>,
    /// Time spent writing pictures and sound.
    busy: Duration,
    /// Time spent finishing the file.
    finish: Duration,
    /// When each picture was written.
    done: Vec<Instant>,
}

/// The encode thread. Dropping it without [`EncodeThread::finish`] stops the thread without
/// finishing the file and waits for it, so no thread outlives the export and the file is
/// closed before anyone deletes it.
struct EncodeThread {
    tx: Option<SyncSender<Msg>>,
    back: Receiver<Vec<u16>>,
    handle: Option<JoinHandle<Encoded>>,
}

impl EncodeThread {
    /// Queues `msg`, waiting while the queue is full. False once the thread has stopped.
    fn send(&self, msg: Msg) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(msg).is_ok())
    }

    /// Closes the queue: the thread writes what is queued, finishes the file and ends.
    fn finish(mut self) -> std::thread::Result<Encoded> {
        self.tx = None;
        self.handle.take().expect("encode thread").join()
    }

    /// Stops the thread without finishing the file (pictures already queued are still
    /// written) and waits for it. `None` if it was already joined.
    fn stop(&mut self) -> Option<std::thread::Result<Encoded>> {
        let handle = self.handle.take()?;
        if let Some(tx) = self.tx.take() {
            // Fails only if the thread already ended.
            let _ = tx.send(Msg::Abort);
        }
        Some(handle.join())
    }
}

impl Drop for EncodeThread {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn spawn_encoder(
    mut writer: Box<dyn MediaWriter>,
    size: (u32, u32),
    frames: u64,
    division: Division,
) -> EncodeThread {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Msg>(3);
    let (back_tx, back) = std::sync::mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("framecut-export-encode".into())
        .spawn(move || {
            let mut out = Encoded {
                summary: Ok(WriteSummary::default()),
                busy: Duration::ZERO,
                finish: Duration::ZERO,
                done: Vec::with_capacity(frames.min(1 << 20) as usize),
            };
            let mut threads = division.opened().encode;
            for msg in rx {
                let t = Instant::now();
                let now = division.now().threads.encode;
                if threads != now {
                    threads = now;
                    writer.set_threads(now);
                }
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
                        out.done.push(Instant::now());
                        r
                    }
                    Msg::Audio(samples) => writer.write_audio(&samples),
                    Msg::Abort => {
                        out.summary = Err(MediaError::Unsupported("aborted".into()));
                        return out;
                    }
                };
                out.busy += t.elapsed();
                if let Err(e) = r {
                    out.summary = Err(e);
                    return out;
                }
            }
            let t = Instant::now();
            out.summary = writer.finish();
            out.finish = t.elapsed();
            out
        })
        .expect("spawn encode thread");
    EncodeThread {
        tx: Some(tx),
        back,
        handle: Some(handle),
    }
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

/// Opens every original the range uses, picture and sound, the way the export will (on the
/// renderer's device), so one this machine can't decode fails the export now and not when it
/// gets there. Returns whether any shown decodes in software: a hardware decoder can still
/// give up on the first frame, so that is decoded too, until one is found. A damaged first
/// frame fails nothing: no clip may show it.
fn open_originals(
    job: &ExportJob,
    ctx: &ExportContext,
    renderer: &dyn FrameRenderer,
    ready: &Ready,
    cancel: &CancelToken,
) -> Result<bool, ExportError> {
    let refused = |path: &Path, clip: ClipId, at: Time, e: MediaError| ExportError::Decode {
        path: path.to_path_buf(),
        message: format!(
            "{} at {} can't be opened: {e}",
            name_of(job, ctx, clip),
            timeline_time(at)
        ),
    };
    let prefs = decode_preferences(renderer, 1);
    let software = |s: &dyn VideoSession| matches!(s.info().path, DecodePath::Software { .. });
    let (mut any, mut opened) = (false, HashSet::new());
    // One at a time: each may take hundreds of megabytes of the device's memory.
    for &(media, clip, at) in &ready.shown {
        let Some(Some(source)) = ready.sources.known(media) else {
            continue;
        };
        if !opened.insert(source.id) {
            continue;
        }
        if cancel.is_cancelled() {
            return Err(ExportError::Cancelled);
        }
        let src = &source.resolved;
        let mut session = ctx
            .providers
            .open_video(&src.path, src.stream, &prefs)
            .map_err(|e| refused(&src.path, clip, at, e))?;
        any = any
            || software(session.as_ref())
            || session.next_frame().is_err()
            || software(session.as_ref());
    }
    let Some(audio) = job.writer_spec().audio else {
        return Ok(any);
    };
    let sounds = in_parallel(&ready.heard, cancel, |(source, ..)| {
        let (path, stream) = (&source.path, source.stream);
        ctx.providers
            .open_audio_with(path, stream, audio.format, DamagePolicy::Report)
            .map(drop)
    });
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    for ((source, clip, at), result) in ready.heard.iter().zip(sounds) {
        if let Some(Err(e)) = result {
            return Err(refused(&source.path, *clip, *at, e));
        }
    }
    Ok(any)
}

/// The files an export reads, as they were before it opened the first. A file put in a source's
/// place before the export gets to its clip opens like the source, and nothing in its pictures
/// says that they are of something else.
struct Originals(Vec<(PathBuf, ClipId, FileState)>);

struct FileState {
    len: u64,
    changed: Option<SystemTime>,
    /// A hash of its first and last [`FileState::END`] bytes; none if they can't be read.
    ends: Option<u64>,
}

impl FileState {
    /// Read at each end: the header, the index and pictures, which differ between any two
    /// recordings (as `fc-catalog` tells sources apart).
    const END: u64 = 64 * 1024;

    fn of(path: &Path) -> Option<FileState> {
        let meta = std::fs::metadata(path).ok()?;
        Some(FileState {
            len: meta.len(),
            changed: meta.modified().ok(),
            ends: FileState::ends(path, meta.len()).ok(),
        })
    }

    fn ends(path: &Path, len: u64) -> std::io::Result<u64> {
        let mut file = std::fs::File::open(path)?;
        let mut end = Vec::new();
        let mut hash = DefaultHasher::new();
        for from in [0, len.saturating_sub(FileState::END)] {
            file.seek(SeekFrom::Start(from))?;
            end.clear();
            file.by_ref().take(FileState::END).read_to_end(&mut end)?;
            hash.write(&end);
        }
        Ok(hash.finish())
    }

    /// Whether the file at `path` is still this one. Its size and time say so in one look. A new
    /// time alone doesn't make it another file (synchronizing, a drive that keeps local time):
    /// then its ends are compared, so that hours of work aren't thrown away for nothing. One
    /// that is gone was read to its end: reading from a disk that is disconnected fails by
    /// itself.
    fn is_at(&self, path: &Path) -> bool {
        let Ok(now) = std::fs::metadata(path) else {
            return true;
        };
        now.len() == self.len
            && (now.modified().ok() == self.changed
                || self.ends.is_some_and(|before| {
                    FileState::ends(path, self.len).is_ok_and(|now| now == before)
                }))
    }
}

impl Originals {
    fn of(ready: &Ready) -> Originals {
        let shown = ready.shown.iter().filter_map(|&(media, clip, _)| {
            let source = ready.sources.known(media)??;
            Some((source.resolved.path.as_path(), clip))
        });
        let heard = ready
            .heard
            .iter()
            .map(|(source, clip, _)| (source.path.as_path(), *clip));
        let mut files: Vec<(PathBuf, ClipId, FileState)> = Vec::new();
        for (path, clip) in shown.chain(heard) {
            // One that isn't there fails when it is opened.
            if !files.iter().any(|(p, ..)| p == path)
                && let Some(state) = FileState::of(path)
            {
                files.push((path.to_path_buf(), clip, state));
            }
        }
        Originals(files)
    }

    /// Fails if a file is another one now.
    fn unchanged(&self, job: &ExportJob, ctx: &ExportContext) -> Result<(), ExportError> {
        for (path, clip, before) in &self.0 {
            if !before.is_at(path) {
                return Err(ExportError::Decode {
                    path: path.clone(),
                    message: format!(
                        "the file of {} was changed or replaced during the export",
                        name_of(job, ctx, *clip)
                    ),
                });
            }
        }
        Ok(())
    }
}

/// What people call `clip`.
fn name_of(job: &ExportJob, ctx: &ExportContext, clip: ClipId) -> String {
    match job.sequence.clip(clip) {
        Some(c) => clip_name(c, &*ctx.resolver),
        None => clip.to_string(),
    }
}

/// How originals are decoded for `renderer`: damage is an error, never a held picture.
/// `frames_held` is set per session by the pool.
fn decode_preferences(renderer: &dyn FrameRenderer, threads: u16) -> DecodePreferences {
    let device = renderer.device();
    DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: threads,
        keep_on_gpu: device.is_some(),
        device,
        frames_held: renderer.depth().max(1) as u16 + 1,
        damage: DamagePolicy::Report,
    }
}

/// Runs `job` on this thread: checks it ([`preflight`]), renders every frame from the
/// originals with `renderer`, encodes, validates the file and moves it to `job.output` (or next
/// to it, see [`ExportJob::or_next_name`]). On any failure or cancellation the partial file is
/// deleted and nothing appears at the output path.
pub fn export(
    job: &ExportJob,
    ctx: &ExportContext,
    renderer: &mut dyn FrameRenderer,
    events: Option<&Sender<ExportEvent>>,
    cancel: &CancelToken,
) -> Result<ExportReport, ExportError> {
    let started = Instant::now();
    // What crashed exports left there also takes up the space this one needs.
    if let Some(folder) = job.output.parent() {
        let here = Path::new(".");
        let folder = if folder == Path::new("") {
            here
        } else {
            folder
        };
        sweep_leftovers(folder, &ctx.files);
    }
    let check = preflight(job, ctx, cancel)?;
    if !check.problems.is_empty() {
        return Err(ExportError::refused(job, check.problems));
    }
    let (count, ready) = (check.frames, check.ready);
    let originals = Originals::of(&ready);
    let rate = job.sequence.frame_rate();
    let spec = job.writer_spec();
    let prefs = ctx.encode_preferences();
    // Decoding and encoding share the budget by what each side does on the CPU.
    let work = ExportWork {
        software_decode: open_originals(job, ctx, &*renderer, &ready, cancel)?,
        software_encode: !check.encoder.is_some_and(|e| e.hardware),
    };
    let division = Division::new(ctx, work);
    let threads = division.opened();
    let prefs = EncodePreferences {
        max_threads: threads.encode,
        pictures: Some(count),
        ..prefs
    };

    if let Some(dir) = job.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|source| ExportError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
    }
    let (temp, held) = reserve_temp(&job.output, &ctx.files)?;
    let mut guard = TempFile {
        path: Some(temp.clone()),
        held: Some(held),
    };
    let writer = ctx.providers.create_writer(&temp, &spec, &prefs)?;
    let info = writer.info().clone();
    send(
        events,
        ExportEvent::Started {
            frames: count,
            encoder: info.video_encoder.clone(),
            pixel_format: info.pixel_format.clone(),
            work,
        },
    );

    let size = (spec.video.width, spec.video.height);
    // Declared after `guard`, so it is dropped (stopped and joined) first.
    let mut enc = spawn_encoder(writer, size, count, division.clone());
    let run = Run {
        job,
        ctx,
        events,
        cancel,
        enc: &enc,
        count,
        size,
        started,
        division,
    };
    let result = run.render_frames(renderer, ready);
    let (times, sources) = match result {
        Ok(r) => r,
        Err(e) => {
            let r = enc.stop().map(|r| r.map(|r| r.summary));
            let aborted =
                |e: &MediaError| matches!(e, MediaError::Unsupported(m) if m == "aborted");
            // An encoder error explains a failed send better than the send does.
            return Err(match (e, r) {
                (ExportError::Cancelled, _) => ExportError::Cancelled,
                (_, Some(Ok(Err(we)))) if !aborted(&we) => ExportError::Write(we),
                (e, _) => e,
            });
        }
    };
    originals.unchanged(job, ctx)?;
    send(events, ExportEvent::Validating);
    let encoded = enc
        .finish()
        .map_err(|_| ExportError::Render("encode thread panicked".into()))?;
    let summary = encoded.summary?;
    let mut times = StageTimes {
        encode: encoded.busy,
        writer: summary.times,
        finish: encoded.finish,
        startup: encoded
            .done
            .first()
            .map_or(Duration::ZERO, |t| t.duration_since(started)),
        ..times
    };
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }

    let t = Instant::now();
    let validation =
        validate(&temp, &ctx.providers, &spec, count).map_err(ExportError::Validation)?;
    times.validate = t.elapsed();
    // A cancel during validation still wins: nothing is published.
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    // Write the data through to the disk, so a crash or power loss after publishing can't
    // leave the output's name on a file the system hadn't finished writing (or, when
    // overwriting, lose the previous file for it). Then let go of the hold, which would keep
    // out our rename too, for a handle that keeps nobody out: opened while the hold still
    // makes the name ours, it tells our file from one put in its place since.
    let t = Instant::now();
    let io_err = |source| ExportError::Io {
        path: temp.clone(),
        source,
    };
    let held = guard.held.take().expect("held until here");
    held.sync_all().map_err(io_err)?;
    let ours = (ctx.files.release)(held, &temp).map_err(io_err)?;
    times.finish += t.elapsed();
    // Right before publishing: a cancel still wins, and a file of the project that appeared
    // at the output since the checks is still never replaced.
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    let output = publish_job(&ours, &temp, job, ctx)?;
    guard.path = None;
    drop(ours);
    sync_parent(&output);
    let mut warnings = info.warnings;
    if output != job.output {
        warnings.push(format!(
            "The name {} was taken or in use when the export finished, so it was saved as {}.",
            file_name(&job.output),
            file_name(&output)
        ));
    }
    // A rename done by linking may leave the temporary name as a second name of the file.
    if temp.exists()
        && let Err(e) = remove_temp(&temp)
    {
        warnings.push(format!(
            "the temporary name {} of the exported file could not be removed: {e}",
            temp.display()
        ));
    }

    let wall = started.elapsed();
    let duration = rate.time_of_frame(count as i64);
    Ok(ExportReport {
        output,
        preset: job.preset,
        frames: count,
        duration,
        encoder: info.video_encoder,
        pixel_format: info.pixel_format,
        decode: sources,
        renderer: renderer.describe(),
        threads,
        encoder_options: info.encoder_options,
        warnings,
        bytes: summary.bytes,
        wall,
        speed: duration.as_secs_f64() / wall.as_secs_f64().max(1e-9),
        steady_speed: steady_speed(rate, &encoded.done),
        times,
        validation,
    })
}

/// What the parts of a running export share.
struct Run<'a> {
    job: &'a ExportJob,
    ctx: &'a ExportContext,
    events: Option<&'a Sender<ExportEvent>>,
    cancel: &'a CancelToken,
    enc: &'a EncodeThread,
    count: u64,
    size: (u32, u32),
    started: Instant,
    division: Division,
}

/// Time left at the pace of the last while. The pace changes along a film (a cut to a source
/// the GPU can't decode, a stretch of titles), so the average since the start would mislead.
#[derive(Debug, Default)]
struct Pace {
    /// Elapsed time and frames done, oldest first.
    recent: VecDeque<(Duration, u64)>,
}

impl Pace {
    /// How far back the pace looks.
    const WINDOW: Duration = Duration::from_secs(20);
    /// The least it needs to say anything.
    const SHORTEST: Duration = Duration::from_secs(2);

    /// `done` of `total` frames are finished after `elapsed`: about how long the rest takes.
    fn remaining(&mut self, elapsed: Duration, done: u64, total: u64) -> Option<Duration> {
        self.recent.push_back((elapsed, done));
        // Keep one from before the window, so the pace always spans it.
        while self
            .recent
            .get(1)
            .is_some_and(|(t, _)| elapsed.saturating_sub(*t) >= Pace::WINDOW)
        {
            self.recent.pop_front();
        }
        if done >= total {
            return Some(Duration::ZERO);
        }
        let &(since, before) = self.recent.front()?;
        let (span, frames) = (elapsed - since, done - before);
        if span < Pace::SHORTEST || frames == 0 {
            return None;
        }
        let left = span.as_secs_f64() * (total - done) as f64 / frames as f64;
        Duration::try_from_secs_f64(left).ok()
    }
}

/// Sends finished pictures and their sound to the encode thread, in output order.
struct Emitter<'a> {
    run: &'a Run<'a>,
    mixer: TimelineAudio,
    /// The file's sound format; `None` writes no sound.
    audio_format: Option<AudioFormat>,
    audio: Vec<f32>,
    /// Picture buffers there are, and those that came back from the encode thread.
    buffers: usize,
    spare: Vec<Vec<u16>>,
    /// First timeline frame.
    first: i64,
    last_progress: Instant,
    pace: Pace,
}

impl Emitter<'_> {
    /// A picture buffer: a returned one, a new one while fewer than four exist, or wait for
    /// the encode thread to return one.
    fn buffer(&mut self, times: &mut StageTimes) -> Result<Vec<u16>, ExportError> {
        if let Some(b) = self.spare.pop() {
            return Ok(b);
        }
        match self.run.enc.back.try_recv() {
            Ok(b) => Ok(b),
            Err(TryRecvError::Empty) if self.buffers < 4 => {
                self.buffers += 1;
                Ok(Vec::new())
            }
            Err(_) => self.returned(times),
        }
    }

    /// Waits for the encode thread to be done with a picture.
    fn returned(&mut self, times: &mut StageTimes) -> Result<Vec<u16>, ExportError> {
        let t = Instant::now();
        let back = self.run.enc.back.recv();
        times.waiting_for_encoder += t.elapsed();
        back.map_err(|_| ExportError::Render("encode thread stopped".into()))
    }

    /// Waits until the encode thread is done with every picture it has.
    fn settle(&mut self, times: &mut StageTimes) -> Result<(), ExportError> {
        while self.spare.len() < self.buffers {
            let back = self.returned(times)?;
            self.spare.push(back);
        }
        Ok(())
    }

    /// Sends output frame `i` and its sound.
    fn emit(
        &mut self,
        i: i64,
        picture: Vec<u16>,
        times: &mut StageTimes,
    ) -> Result<(), ExportError> {
        let seq = &self.run.job.sequence;
        let rate = seq.frame_rate();
        let t = Instant::now();
        let sent = self
            .run
            .enc
            .send(Msg::Video(rate.time_of_frame(i), picture));
        times.waiting_for_encoder += t.elapsed();
        if !sent {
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
                self.run.ctx.resolver.as_ref(),
                format,
                start,
                len,
                &mut self.audio,
            );
            times.audio += t.elapsed();
            // Sound that couldn't be read would leave a silent gap: stop now, not at the end.
            self.audio_errors(start..start + len)?;
            // Shares the queue with pictures, so it waits for the encoder as often as they do.
            let t = Instant::now();
            let sent = self.run.enc.send(Msg::Audio(self.audio.clone()));
            times.waiting_for_encoder += t.elapsed();
            if !sent {
                return Err(ExportError::Render("encode thread stopped".into()));
            }
        }

        let (done, total) = (i as u64 + 1, self.run.count);
        if done == total || self.last_progress.elapsed() >= Duration::from_millis(250) {
            self.last_progress = Instant::now();
            let elapsed = self.run.started.elapsed();
            let remaining = self.pace.remaining(elapsed, done, total);
            send(
                self.run.events,
                ExportEvent::Progress(ExportProgress {
                    frames_done: done,
                    frames_total: total,
                    elapsed,
                    speed: rate.time_of_frame(done as i64).as_secs_f64()
                        / elapsed.as_secs_f64().max(1e-9),
                    remaining,
                }),
            );
        }
        Ok(())
    }

    /// Fails when the mixer couldn't open or decode sound of `range` (damage included), naming
    /// the clips heard there.
    fn audio_errors(&self, range: Range<Time>) -> Result<(), ExportError> {
        let Some(failure) = self.mixer.failure() else {
            return Ok(());
        };
        let at = timeline_time(range.start);
        let seq = &self.run.job.sequence;
        let resolver = &*self.run.ctx.resolver;
        let mut heard: Vec<_> = seq
            .audio_parts(range)
            .iter()
            .filter(|p| {
                resolver
                    .audio(p.media, true)
                    .is_some_and(|s| s.path == failure.path)
            })
            .filter_map(|p| seq.clip(p.clip))
            .map(|c| clip_name(c, resolver))
            .collect();
        heard.dedup();
        // The path alone, if a resolver changed its mind.
        let path = match heard.is_empty() {
            true => failure.path.clone(),
            false => heard.join(" and ").into(),
        };
        Err(ExportError::Decode {
            path,
            message: format!("the sound at {at} could not be read: {}", failure.message),
        })
    }

    /// Reads the oldest picture in flight and emits it.
    fn finish_one(
        &mut self,
        renderer: &mut dyn FrameRenderer,
        pending: &mut VecDeque<i64>,
        times: &mut StageTimes,
    ) -> Result<(), ExportError> {
        if pending.is_empty() {
            return Ok(());
        }
        let mut buf = self.buffer(times)?;
        let i = pending.pop_front().expect("a picture in flight");
        let t = Instant::now();
        renderer.finish(&mut buf).map_err(ExportError::Render)?;
        times.readback += t.elapsed();
        let (w, h) = self.run.size;
        if buf.len() != w as usize * h as usize * 4 {
            return Err(ExportError::Render(format!(
                "renderer returned {} values for {w}x{h}",
                buf.len()
            )));
        }
        self.emit(i, buf, times)
    }
}

/// The decoders of the range's originals, each run of clips with its own.
struct Decoders<'a> {
    run: &'a Run<'a>,
    pool: CursorPool,
    /// Clips that show at once, most of the time: they share the decoding threads.
    usual_runs: u16,
    /// Where the pictures of each source start and end.
    spans: &'a HashMap<MediaId, Span>,
    /// The last hole found between two pictures of each source that the file itself has. A
    /// clip shows a hole for several frames.
    holes: HashMap<MediaId, (Time, Time)>,
    /// How each source decodes, for the report.
    used: Vec<String>,
}

impl<'a> Decoders<'a> {
    fn new(run: &'a Run<'a>, ready: &'a Ready, renderer: &dyn FrameRenderer) -> Decoders<'a> {
        // Room for the busiest frame and one idle session, which the next clip's file switches
        // to instead of opening a decoder. Each holds what it decodes ahead and the pictures
        // the renderer still draws.
        let sessions = ready.peak_runs.max(1) + 1;
        let mut limits = CompositionLimits {
            max_sessions: sessions,
            max_extra_surfaces: 0,
            min_queue_frames: 1,
            submissions_in_flight: renderer.depth().max(1) as u16,
        };
        // At a cut that needs new decoders for every layer, the old ones close while the
        // renderer still draws their pictures.
        let drawn = ready.peak_runs.saturating_mul(limits.submissions_in_flight);
        limits.max_extra_surfaces = limits
            .held_per_run(1)
            .saturating_mul(sessions)
            .saturating_add(drawn);
        let threads = (run.division.opened().decode / ready.usual_runs).max(1);
        let mut pool = CursorPool::new(limits, 1, decode_preferences(renderer, threads));
        pool.begin(ready.program.id(), 0);
        Decoders {
            run,
            pool,
            usual_runs: ready.usual_runs,
            spans: &ready.spans,
            holes: HashMap::new(),
            used: Vec::new(),
        }
    }

    /// Decoders opened from now on share `threads` threads.
    fn set_threads(&mut self, threads: u16, renderer: &dyn FrameRenderer) {
        let each = (threads / self.usual_runs).max(1);
        self.pool.set_prefs(decode_preferences(renderer, each));
    }

    /// Decodes every picture `slot` needs, each the one its source shows at exactly that time.
    fn decode(&mut self, slot: &mut Slot, sources: &Sources) -> Result<(), ExportError> {
        self.pool
            .reserve(slot)
            .map_err(|e| ExportError::Render(e.to_string()))?;
        for i in 0..slot.requests.len() {
            let request = slot.requests[i];
            let fail = |path: &Path, what: &str, why: String| ExportError::Decode {
                path: path.to_path_buf(),
                message: format!(
                    "{} at {} {what} its source time {:.3} s: {why}",
                    name_of(self.run.job, self.run.ctx, request.clip),
                    timeline_time(slot.time),
                    request.wanted_pts.as_secs_f64()
                ),
            };
            let missing = |path: &Path, why: String| fail(path, "has no picture for", why);
            let source = request.source.and_then(|id| sources.get(id));
            let Some(source) = source else {
                return Err(missing(Path::new(""), "the original can't be found".into()));
            };
            let path = &source.resolved.path;
            let picture = match self.pool.picture(&request, source, &self.run.ctx.providers) {
                Ok(picture) => picture,
                Err(RunError::Failed { error, .. }) => {
                    return Err(fail(path, "can't be read at", error.to_string()));
                }
                Err(RunError::NoFrame) => return Err(missing(path, "it holds no pictures".into())),
                Err(e) => return Err(missing(path, e.to_string())),
            };
            // A picture held over time it doesn't cover would export as a frozen film that
            // validation can't tell from a real one: stop, and say which clip and when. A
            // file cut without encoding is made that way.
            let cursor = self.pool.cursor(request.run);
            let len = picture
                .frame
                .frame()
                .duration
                .filter(|d| *d > Time::ZERO)
                .or_else(|| self.spans.get(&request.media).map(|s| s.len));
            let next = cursor.and_then(|c| c.next_pts());
            let (pts, wanted) = (picture.actual_pts, request.wanted_pts);
            if let Some(why) = coverage_gap(pts, len, next, wanted) {
                let span = self.spans.get(&request.media);
                let made_so = match next {
                    Some(next) => {
                        let hole = self.holes.entry(request.media);
                        is_hole(hole, &self.run.ctx.providers, source, (pts, next))
                            .map_err(|e| fail(path, "can't be read at", e.to_string()))?
                    }
                    None => span.is_some_and(|s| pts >= s.last && s.holds_last(wanted)),
                };
                if !made_so {
                    return Err(missing(path, why));
                }
            }
            if let Some(cursor) = cursor {
                let how = describe(cursor.info(), source);
                if !self.used.contains(&how) {
                    self.used.push(how);
                }
            }
            slot.pictures[i] = PictureState::Ready(picture);
        }
        Ok(())
    }
}

/// Whether the file of `source` itself has nothing between the pictures at these two times.
/// `known` is the last hole found in it.
fn is_hole(
    known: Entry<'_, MediaId, (Time, Time)>,
    providers: &ProviderRegistry,
    source: &SourceEntry,
    hole: (Time, Time),
) -> Result<bool, MediaError> {
    if matches!(&known, Entry::Occupied(known) if *known.get() == hole) {
        return Ok(true);
    }
    let file = &source.resolved;
    match providers.is_gap(&file.path, file.stream, hole.0, hole.1) {
        Ok(true) => {
            known.insert_entry(hole);
            Ok(true)
        }
        Ok(false) | Err(MediaError::Unsupported(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// How `source` decodes, for reports.
fn describe(info: &VideoSessionInfo, source: &SourceEntry) -> String {
    let path = match &info.path {
        DecodePath::Hardware { device, gpu_frames } => {
            let frames = if *gpu_frames { " (GPU frames)" } else { "" };
            format!("{} on {device}{frames}", info.decoder)
        }
        DecodePath::Software { threads } => {
            format!("{} in software, {threads} threads", info.decoder)
        }
    };
    let name = source.resolved.path.file_name().unwrap_or_default();
    let name = name.to_string_lossy();
    match &info.fallback_reason {
        Some(r) => format!("{name}: {path} ({r})"),
        None => format!("{name}: {path}"),
    }
}

/// The first clip of `plan` that would be drawn without its picture, grade, LUT or title. A
/// plan leaves out what isn't ready, which is right for preview and never for an export; the
/// checks before should make this impossible.
fn incomplete(plan: &FramePlan<'_>, program: &Program) -> Option<(ClipId, &'static str)> {
    let sides = plan.slot.layers.iter().flat_map(|l| l.sides());
    sides.into_iter().find_map(|side| {
        let missing = match side.input {
            Input::File { look, .. } => {
                let (grade, _) = program.grade(look)?;
                let lut = grade.is_some_and(|g| g.lut.is_some() && g.lut_strength > 0.0);
                match plan.appearance(look) {
                    _ if plan.picture(side).is_none() => "picture",
                    None => "grade",
                    Some(a) if lut && a.grade.lut.is_none() => "LUT",
                    Some(_) => return None,
                }
            }
            Input::Title(_) if !plan.titles.cover(plan.slot) => "title image",
            Input::Title(_) | Input::Solid(_) | Input::Inactive => return None,
        };
        Some((side.clip, missing))
    })
}

impl Run<'_> {
    fn render_frames(
        &self,
        renderer: &mut dyn FrameRenderer,
        ready: Ready,
    ) -> Result<(StageTimes, Vec<String>), ExportError> {
        // Output frames started on the renderer and not yet emitted, oldest first.
        let mut pending = VecDeque::new();
        let result = self.render_all(renderer, ready, &mut pending);
        if result.is_err() {
            // Leave the renderer with nothing in flight, so it can be used again.
            let mut scratch = Vec::new();
            for _ in pending.drain(..) {
                let _ = renderer.finish(&mut scratch);
            }
        }
        result
    }

    fn render_all(
        &self,
        renderer: &mut dyn FrameRenderer,
        mut ready: Ready,
        pending: &mut VecDeque<i64>,
    ) -> Result<(StageTimes, Vec<String>), ExportError> {
        let depth = renderer.depth().max(1);
        let (width, height) = self.size;
        let target = renderer.target(width, height);
        // Every media was resolved by the check; slots only look the answers up.
        let mut sources = std::mem::replace(&mut ready.sources, Sources::new(Resolve::Original));
        let mut decoders = Decoders::new(self, &ready, renderer);
        let program = &*ready.program;
        let mut evaluator = Evaluator::new(program);
        let mut slot = program.slot();
        let mut looks = LookTable::new(program, None);
        let title_images = TitleCache::default();
        let mut titles = TitleBindings::empty();
        let mut times = StageTimes::default();
        let mut out = Emitter {
            run: self,
            mixer: TimelineAudio::new(self.ctx.providers.clone(), true),
            audio_format: self.job.writer_spec().audio.map(|a| a.format),
            audio: Vec::new(),
            buffers: 0,
            spare: Vec::new(),
            first: ready.first,
            last_progress: Instant::now(),
            pace: Pace::default(),
        };
        let mut portion = self.division.start();
        for i in 0..self.count as i64 {
            if self.cancel.is_cancelled() {
                return Err(ExportError::Cancelled);
            }
            let now = self.division.now();
            if portion != now {
                portion = now;
                decoders.set_threads(now.threads.decode, renderer);
                renderer.set_threads(now.total);
            }
            if portion.turns {
                out.settle(&mut times)?;
            }
            evaluator.evaluate_into(ready.first + i, 0, &mut slot);
            if slot.is_empty() {
                // Gaps are black. Earlier pictures go out first to keep the order.
                while !pending.is_empty() {
                    out.finish_one(renderer, pending, &mut times)?;
                }
                let mut buf = out.buffer(&mut times)?;
                fill_black(&mut buf, width, height);
                out.emit(i, buf, &mut times)?;
                continue;
            }
            let t = Instant::now();
            sources.resolve_slot(&mut slot, &*self.ctx.resolver);
            decoders.decode(&mut slot, &sources)?;
            times.decode += t.elapsed();

            let t = Instant::now();
            looks.prepare(&slot, program, &sources, &ready.luts);
            if !titles.cover(&slot) {
                titles = TitleBindings::for_slot(program, &slot, width, height, &title_images);
            }
            let plan = bind(&slot, &looks, &titles, target);
            if let Some((clip, missing)) = incomplete(&plan, program) {
                return Err(ExportError::Render(format!(
                    "{clip} at {} lost its {missing}",
                    timeline_time(slot.time)
                )));
            }
            renderer.begin_plan(&plan).map_err(ExportError::Render)?;
            times.render += t.elapsed();
            pending.push_back(i);
            if pending.len() >= depth {
                out.finish_one(renderer, pending, &mut times)?;
            }
        }
        while !pending.is_empty() {
            out.finish_one(renderer, pending, &mut times)?;
        }
        Ok((times, decoders.used))
    }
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

    /// Cancels like [`ExportHandle::cancel`] from anywhere, for callers that hand this to a
    /// thread waiting for its events.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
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
    fn steady_speed_leaves_out_the_start() {
        let t0 = Instant::now();
        // A slow first second (startup), then 24 frames every half second: 2x real time.
        let mut done = vec![t0 + Duration::from_secs(1)];
        for i in 1..240u64 {
            done.push(done[0] + Duration::from_millis(i * 500 / 24));
        }
        let speed = steady_speed(FrameRate::FPS_24, &done).unwrap();
        assert!((speed - 2.0).abs() < 0.01, "{speed}");
        assert_eq!(steady_speed(FrameRate::FPS_24, &done[..2]), None);
        assert!(steady_speed(FrameRate::FPS_24, &done[..3]).is_some());
    }

    #[test]
    fn time_left_follows_the_pace_of_the_last_while() {
        let secs = Duration::from_secs;
        let mut pace = Pace::default();
        // Ten seconds of checks before the first frame, then ten frames a second.
        assert_eq!(pace.remaining(secs(10), 1, 1000), None);
        assert_eq!(pace.remaining(secs(11), 11, 1000), None, "too soon to say");
        for t in 12..=40 {
            let done = 1 + (t - 10) * 10;
            let left = pace.remaining(secs(t), done, 1000).unwrap();
            let want = (1000 - done) as f64 / 10.0;
            assert!((left.as_secs_f64() - want).abs() < 1e-6, "{left:?} at {t}");
        }
        // The film gets slow: one frame a second. The old pace is forgotten.
        for t in 41..=70 {
            pace.remaining(secs(t), 301 + (t - 40), 1000);
        }
        let left = pace.remaining(secs(71), 332, 1000).unwrap();
        assert!((left.as_secs_f64() - 668.0).abs() < 1.0, "{left:?}");
        // Nothing done for longer than it looks back: no pace, rather than a made-up one.
        pace.remaining(secs(100), 332, 1000);
        assert_eq!(pace.remaining(secs(130), 332, 1000), None);
        assert_eq!(pace.remaining(secs(131), 1000, 1000), Some(Duration::ZERO));
    }
}
