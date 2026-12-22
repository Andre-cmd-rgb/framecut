//! The export loop.
//!
//! Two threads share the work so the GPU and the encoder overlap: the export thread decodes
//! each original frame, renders it and mixes its sound; an encode thread converts and
//! encodes it. A bounded queue of three pictures between them keeps memory flat (a 4K
//! 16-bit picture is 66 MB) and makes the faster side wait for the slower one instead of
//! spinning. Nothing polls: both sides block on the queue.

use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fc_core::{FrameRate, MediaId, Rational, Time};
use fc_media::{
    AudioFormat, DecodePath, DecodePreferences, EncodePreferences, EncoderInfo, HardwarePreference,
    MediaError, MediaWriter, Rgba16Picture, VideoSession, WriteSummary, WriterTimes,
};
use fc_playback::TimelineAudio;
use fc_playback::grade::{GradeParams, LutCache};
use fc_power::PreviewCeiling;
use fc_render::{OutputEncoding, RenderLook};
use fc_timeline::{NO_MEDIA, Sequence};

use crate::cursor::Sources;
use crate::job::sample_at;
use crate::validate::{Validation, validate};
use crate::{
    CancelToken, ExportContext, ExportError, ExportFiles, ExportJob, ExportThreads, ExportWork,
    FrameRenderer, Preset, export_threads,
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
    /// How CPU threads were shared between decoding and encoding.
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

/// What every temporary export file has in its name, between the output's stem and its
/// extension, followed by a token unique to the job.
pub const PARTIAL_MARKER: &str = ".framecut-partial-";

/// A temporary file name for `output` with `token`, next to it so publishing never crosses
/// volumes.
fn temp_candidate(output: &Path, token: &str) -> PathBuf {
    let mut name = output
        .file_stem()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| "export".into());
    name.push(PARTIAL_MARKER);
    name.push(token);
    // No trailing dot without an extension: Windows drops it, so the name would change.
    if let Some(ext) = output.extension() {
        name.push(".");
        name.push(ext);
    }
    output.with_file_name(name)
}

/// Whether `path` is a temporary file of an export to `output`, finished or not.
pub fn is_partial_of(path: &Path, output: &Path) -> bool {
    let (Some(name), Some(stem)) = (
        path.file_name().and_then(|n| n.to_str()),
        output.file_stem().and_then(|n| n.to_str()),
    ) else {
        return false;
    };
    path.parent() == output.parent()
        && name
            .strip_prefix(stem)
            .is_some_and(|rest| rest.starts_with(PARTIAL_MARKER))
}

/// Creates a new, empty temporary file for `output` with the first of `tokens` whose name is
/// free, and keeps it open. Creation is exclusive, so the file can't be anyone else's: an
/// existing file with that name, or another export's temporary file, is skipped and never
/// touched. While the returned handle is open nobody can rename, replace or delete the file
/// (with the platform's [`ExportFiles::create_held`]), so the writer, which opens it again
/// by name, writes into this file and never into one put in its place.
fn reserve_temp_with(
    output: &Path,
    tokens: impl IntoIterator<Item = String>,
    files: &ExportFiles,
) -> Result<(PathBuf, File), ExportError> {
    let mut last = None;
    for token in tokens {
        let path = temp_candidate(output, &token);
        match (files.create_held)(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(path),
            Err(source) => return Err(ExportError::Io { path, source }),
        }
    }
    Err(ExportError::Io {
        path: last.unwrap_or_else(|| output.to_path_buf()),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free name for the temporary file",
        ),
    })
}

/// Reserves a temporary file for `output`, named after this process and a per-process
/// counter, and holds it (see [`reserve_temp_with`]).
fn reserve_temp(output: &Path, files: &ExportFiles) -> Result<(PathBuf, File), ExportError> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    reserve_temp_with(
        output,
        (0..64).map(|_| format!("{pid:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed))),
        files,
    )
}

/// How long renaming, linking or deleting an export's file keeps trying while another
/// program has the file open. On Windows a file open without delete sharing can't be
/// renamed, replaced or deleted, and virus scanners, the search indexer and thumbnailers
/// open new files right after they are written and let go a moment later. A file held for
/// longer (a player showing the previous export) fails after this.
const BUSY_RETRY: Duration = Duration::from_secs(5);

/// Whether waiting might fix `e`: anything but errors that say what the file system is or
/// holds. A sharing violation has no portable kind, so unknown errors count as busy.
fn may_be_busy(e: &io::Error) -> bool {
    use io::ErrorKind::*;
    !matches!(
        e.kind(),
        NotFound
            | AlreadyExists
            | InvalidInput
            | InvalidFilename
            | Unsupported
            | CrossesDevices
            | StorageFull
            | ReadOnlyFilesystem
            | QuotaExceeded
            | FileTooLarge
            | IsADirectory
            | NotADirectory
            | DirectoryNotEmpty
            | TooManyLinks
            | OutOfMemory
    )
}

/// Runs `op` until it succeeds, fails in a way waiting can't fix, or `budget` has passed,
/// sleeping between tries (10 ms, doubling up to 250 ms). Only failures wait.
fn retry_within<T>(budget: Duration, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let started = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        match op() {
            Err(e) if may_be_busy(&e) && started.elapsed() + pause <= budget => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(250));
            }
            r => return r,
        }
    }
}

fn retry_busy<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_within(BUSY_RETRY, op)
}

/// Deletes `path`, a temporary file this job created; gone already is fine.
fn remove_temp(path: &Path) -> io::Result<()> {
    retry_busy(|| match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    })
}

/// Flushes the directory entry where the platform allows opening a directory as a file
/// (not Windows, where renaming and linking are recorded by the file system's journal).
fn sync_parent(path: &Path) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && let Ok(dir) = std::fs::File::open(dir)
    {
        let _ = dir.sync_all();
    }
}

/// Moves the finished temporary file, the one `file` is open on, from `temp` to `output`,
/// and only that file: one put at `temp` in its place after the hold ended is never
/// published ([`ExportFiles::rename`]). Without `overwrite` an existing file at `output` is
/// never replaced, even one that appears at the last moment: the rename itself refuses a
/// taken name, atomically (a file system that can't do that fails the export instead of
/// checking first). With `overwrite` the file replaces what is there, also atomically.
/// Either way it waits a while for a file another program has open ([`BUSY_RETRY`]).
fn publish(
    file: &File,
    temp: &Path,
    output: &Path,
    overwrite: bool,
    files: &ExportFiles,
) -> Result<(), ExportError> {
    let result = retry_busy(|| (files.rename)(file, temp, output, overwrite));
    result.map_err(|source| match source.kind() {
        io::ErrorKind::AlreadyExists => ExportError::OutputExists(output.to_path_buf()),
        _ => ExportError::Io {
            path: output.to_path_buf(),
            source,
        },
    })
}

/// Whether two names are equal without case, as file systems that ignore case may compare
/// them. Windows compares letter by letter in upper case, where `ſ` and `s`, or `ı` and `i`,
/// are one letter; Rust's lower case keeps those apart, so either case matching counts.
/// A false match only refuses an export.
fn same_text_without_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase() || a.to_uppercase() == b.to_uppercase()
}

/// `path` made absolute and normalized, without an extended-length prefix (`\\?\`,
/// `\\?\UNC\`), so both spellings of a Windows path compare equal.
fn plain_absolute(path: &Path) -> Option<String> {
    let s = std::path::absolute(path)
        .ok()?
        .to_string_lossy()
        .into_owned();
    Some(if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    })
}

/// Whether two paths name the same place, for files that don't exist (so have no identity
/// to compare): the same name without case, in the same folder. The folders are compared by
/// identity when both exist (which sees through short names, links, mapped drives and
/// extended-length spellings), else by their normalized spelling without case.
fn same_name(a: &Path, b: &Path, files: &ExportFiles) -> bool {
    let (Some(name_a), Some(name_b)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    if !same_text_without_case(&name_a.to_string_lossy(), &name_b.to_string_lossy()) {
        return false;
    }
    let folder = |p: &Path| match p.parent() {
        Some(d) if d.as_os_str().is_empty() => PathBuf::from("."),
        Some(d) => d.to_path_buf(),
        None => PathBuf::new(),
    };
    let (dir_a, dir_b) = (folder(a), folder(b));
    if dir_a.is_dir()
        && dir_b.is_dir()
        && let Ok(same) = (files.same_file)(&dir_a, &dir_b)
    {
        return same;
    }
    match (plain_absolute(&dir_a), plain_absolute(&dir_b)) {
        (Some(a), Some(b)) => same_text_without_case(&a, &b),
        _ => false,
    }
}

/// Every file an export must never replace: the job's inventory (every file of the project)
/// and the files the sequence itself uses.
fn protected_files(job: &ExportJob, ctx: &ExportContext) -> Vec<PathBuf> {
    let mut files = job.protected.clone();
    for f in sequence_files(&job.sequence, ctx) {
        if !files.contains(&f) {
            files.push(f);
        }
    }
    files
}

/// The protected file `output` is, if any. An existing output is compared by identity
/// ([`ExportFiles::same_file`]: volume and file number with the platform's), which sees
/// through case, short names, links, aliases and other spellings; a missing one by name,
/// against protected files that are missing too.
fn protected_at(output: &Path, protected: &[PathBuf], files: &ExportFiles) -> Option<PathBuf> {
    if !output.exists() {
        return protected
            .iter()
            .find(|p| !p.exists() && same_name(p, output, files))
            .cloned();
    }
    protected
        .iter()
        .find(|p| {
            p.exists()
                && match (files.same_file)(p, output) {
                    Ok(same) => same,
                    // A file system that can't identify files (some network shares):
                    // compare where links lead.
                    Err(_) => same_resolved(p, output),
                }
        })
        .cloned()
}

/// Whether two existing paths lead to the same place after resolving links.
fn same_resolved(a: &Path, b: &Path) -> bool {
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// The temporary file this job created: held open while it is written (see
/// [`reserve_temp_with`]) and deleted unless it was published. Declared before the
/// [`EncodeThread`] writing it, so the thread has stopped and closed the file by the time
/// this runs, also when the export thread panics.
struct TempFile {
    path: Option<PathBuf>,
    held: Option<File>,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // Our own hold would stop the deletion too.
        self.held = None;
        if let Some(p) = self.path.take() {
            let _ = remove_temp(&p);
        }
    }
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

fn spawn_encoder(mut writer: Box<dyn MediaWriter>, size: (u32, u32), frames: u64) -> EncodeThread {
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

/// Files of every clip in `seq`, inside the export range or not: each media's original and
/// its preview sources (camera or generated proxies), and the LUTs of clip grades. An export
/// must never replace one.
fn sequence_files(seq: &Sequence, ctx: &ExportContext) -> Vec<PathBuf> {
    let clips = || seq.tracks().flat_map(|t| t.clips());
    let media: HashSet<MediaId> = clips()
        .map(|c| c.media)
        .filter(|&m| m != NO_MEDIA)
        .collect();
    let mut files: Vec<PathBuf> = Vec::new();
    for lut in clips().filter_map(|c| GradeParams::from_operations(&c.operations)?.lut) {
        if !files.contains(&lut) {
            files.push(lut);
        }
    }
    for m in media {
        let sources = [
            ctx.resolver.original(m),
            ctx.resolver.preview(m, PreviewCeiling::ProxyAtViewerSize),
            ctx.resolver
                .preview(m, PreviewCeiling::OriginalsAtViewerSize),
        ];
        // Music has no picture to resolve, and a clip's sound may come from another file.
        let sound = [true, false].map(|original| ctx.resolver.audio(m, original));
        let paths = sources
            .into_iter()
            .flatten()
            .map(|s| s.path)
            .chain(sound.into_iter().flatten().map(|a| a.path));
        for path in paths {
            if !files.contains(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// Whether any of `media` decodes in software. Each source is opened the way the export will
/// open it (on the renderer's device) and, unless it already says it decodes in software,
/// decodes its first frame, since a hardware decoder can still give up on the first frame.
/// Stops at the first software one. A source that can't be opened counts as software; the
/// export reports its error when it gets there.
fn decodes_in_software(
    ctx: &ExportContext,
    renderer: &dyn FrameRenderer,
    media: &[MediaId],
) -> bool {
    let device = renderer.device();
    let prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: 1,
        keep_on_gpu: device.is_some(),
        device,
        frames_held: renderer.depth().max(1) as u16 + 1,
        ..Default::default()
    };
    let software = |s: &dyn VideoSession| matches!(s.info().path, DecodePath::Software { .. });
    let mut seen = HashSet::new();
    media.iter().any(|&m| {
        let Some(src) = ctx.resolver.original(m) else {
            return true;
        };
        if !seen.insert((src.path.clone(), src.stream)) {
            return false;
        }
        match ctx.providers.open_video(&src.path, src.stream, &prefs) {
            Ok(mut s) => software(s.as_ref()) || s.next_frame().is_err() || software(s.as_ref()),
            Err(_) => true,
        }
    })
}

/// Checks the job before any file is created: frames to export, every original in the range
/// online, the output path free (unless overwriting) and not a file the sequence uses.
/// Returns the first frame, the number of frames, and the media shown in the range.
fn preflight(
    job: &ExportJob,
    ctx: &ExportContext,
) -> Result<(i64, u64, Vec<MediaId>), ExportError> {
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
    let video = media.clone();
    let range = rate.time_of_frame(first)..rate.time_of_frame(first + count as i64);
    for part in seq.audible(range) {
        if seen.insert(part.media) {
            media.push(part.media);
        }
    }
    for m in media {
        // A clip without sound on an audio track is silent, not missing; music has no picture.
        let picture = ctx.resolver.original(m).map(|s| s.path);
        let path = if video.contains(&m) {
            picture
        } else {
            picture.or_else(|| ctx.resolver.audio(m, true).map(|a| a.path))
        };
        if !path.ok_or(ExportError::MediaOffline(m))?.exists() {
            return Err(ExportError::MediaOffline(m));
        }
    }
    // Publishing replaces the output when overwriting is allowed: it may not be any file of
    // the project (checked again right before publishing). The temporary file is always a
    // new file.
    if protected_at(&job.output, &protected_files(job, ctx), &ctx.files).is_some() {
        return Err(ExportError::WouldOverwriteSource(job.output.clone()));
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
    Ok((first, count, video))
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
    let (first, count, video) = preflight(job, ctx)?;
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let spec = job.preset.writer_spec(rate);
    let prefs = ctx.encode_preferences();

    let probe = ctx.providers.probe_encoder(&spec.video, &prefs);
    let Some(encoder) = probe.chosen() else {
        return Err(ExportError::PresetUnavailable {
            preset: job.preset.label(),
            reason: probe.unavailable_reason(),
        });
    };
    // Decoding and encoding share the budget by what each side does on the CPU.
    let threads = ctx.threads.unwrap_or_else(|| {
        let work = ExportWork {
            software_decode: decodes_in_software(ctx, &*renderer, &video),
            software_encode: !encoder.hardware,
        };
        ExportThreads::split(export_threads(&ctx.profile), work)
    });
    let prefs = EncodePreferences {
        max_threads: threads.encode,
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
        },
    );

    let size = job.preset.size();
    // Declared after `guard`, so it is dropped (stopped and joined) first.
    let mut enc = spawn_encoder(writer, size, count);
    let result = render_frames(
        job, ctx, renderer, events, cancel, &enc, first, count, started, threads,
    );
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
    // out our rename too, keeping a handle that keeps nobody out: opened while the hold
    // still makes the name ours, it tells our file from one put in its place since.
    let t = Instant::now();
    let io_err = |source| ExportError::Io {
        path: temp.clone(),
        source,
    };
    let ours = retry_busy(|| File::open(&temp)).map_err(io_err)?;
    if let Some(held) = guard.held.take() {
        held.sync_all().map_err(io_err)?;
    }
    times.finish += t.elapsed();
    // Right before publishing: a cancel still wins, and a file of the project that appeared
    // at the output since the checks is still never replaced.
    if cancel.is_cancelled() {
        return Err(ExportError::Cancelled);
    }
    if job.overwrite && protected_at(&job.output, &protected_files(job, ctx), &ctx.files).is_some()
    {
        return Err(ExportError::WouldOverwriteSource(job.output.clone()));
    }
    publish(&ours, &temp, &job.output, job.overwrite, &ctx.files)?;
    guard.path = None;
    drop(ours);
    sync_parent(&job.output);
    let mut warnings = info.warnings;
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
        output: job.output.clone(),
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

/// Fails when the mixer couldn't open or decode the sound of a clip. (Its providers decide
/// what counts: one that skips damaged packets reports none for them.)
fn audio_errors(mixer: &TimelineAudio) -> Result<(), ExportError> {
    match mixer.failure() {
        None => Ok(()),
        Some(f) => Err(ExportError::Decode {
            path: f.path.clone(),
            message: format!("its sound could not be read: {}", f.message),
        }),
    }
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
        let sent = self.enc.send(Msg::Video(rate.time_of_frame(i), picture));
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
                self.ctx.resolver.as_ref(),
                format,
                start,
                len,
                &mut self.audio,
            );
            times.audio += t.elapsed();
            // Sound that couldn't be read would leave a silent gap: stop now, not at the end.
            audio_errors(&self.mixer)?;
            // Shares the queue with pictures, so it waits for the encoder as often as they do.
            let t = Instant::now();
            let sent = self.enc.send(Msg::Audio(self.audio.clone()));
            times.waiting_for_encoder += t.elapsed();
            if !sent {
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
    times.readback += t.elapsed();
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
    threads: ExportThreads,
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
    threads: ExportThreads,
    pending: &mut VecDeque<i64>,
) -> Result<(StageTimes, Vec<String>), ExportError> {
    let seq = &job.sequence;
    let rate = seq.frame_rate();
    let size = job.preset.size();
    let device = renderer.device();
    let depth = renderer.depth().max(1);
    let decode_prefs = DecodePreferences {
        hardware: HardwarePreference::Prefer,
        max_threads: threads.decode,
        keep_on_gpu: device.is_some(),
        device,
        // Pictures in flight on the renderer, plus the cursor's look-ahead.
        frames_held: depth as u16 + 1,
        ..Default::default()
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
        // A picture held over time it doesn't cover would export as a frozen film that
        // validation can't tell from a real one: stop, and say which clip and when.
        if let Some(why) = cursor.gap_at(at) {
            let timeline = rate.time_of_frame(first + i);
            return Err(ExportError::Decode {
                path: src.path.clone(),
                message: format!(
                    "the clip at {:.3} s on the timeline has no picture for its source time \
                     {:.3} s: {why}",
                    timeline.as_secs_f64(),
                    at.as_secs_f64()
                ),
            });
        }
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
    audio_errors(&out.mixer)?;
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

    /// The standard library's file operations, with a held temporary file on Windows the way
    /// the platform adapter holds it: no delete sharing.
    const FILES: ExportFiles = ExportFiles {
        #[cfg(windows)]
        create_held: |path| {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .share_mode(FILE_SHARE_READ_WRITE)
                .open(path)
        },
        ..ExportFiles::PORTABLE
    };

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "framecut-run-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn temp_file_sits_next_to_the_output() {
        let out = Path::new("exports").join("film.mp4");
        let temp = temp_candidate(&out, "1f-0");
        assert_eq!(
            temp,
            Path::new("exports").join("film.framecut-partial-1f-0.mp4")
        );
        assert!(is_partial_of(&temp, &out));
        assert!(!is_partial_of(&out, &out));
        assert!(!is_partial_of(
            &Path::new("elsewhere").join("film.framecut-partial-1f-0.mp4"),
            &out
        ));
        // No trailing dot without an extension (Windows would drop it).
        assert_eq!(
            temp_candidate(Path::new("film"), "2"),
            Path::new("film.framecut-partial-2")
        );
    }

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
    fn reserving_never_touches_an_existing_file() {
        let dir = scratch("reserve");
        let out = dir.join("film.mp4");
        // Someone's file sits at the first name, and the old fixed temporary name is taken.
        let taken = temp_candidate(&out, "a");
        std::fs::write(&taken, b"keep me").unwrap();
        let old = dir.join("film.framecut-partial.mp4");
        std::fs::write(&old, b"keep me too").unwrap();
        let (temp, held) =
            reserve_temp_with(&out, ["a".to_string(), "b".to_string()], &FILES).unwrap();
        assert_eq!(temp, temp_candidate(&out, "b"));
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
        assert_eq!(std::fs::read(&old).unwrap(), b"keep me too");
        // Every name taken: an error, still nothing touched.
        assert!(reserve_temp_with(&out, ["a".to_string(), "b".to_string()], &FILES).is_err());
        assert_eq!(std::fs::read(&taken).unwrap(), b"keep me");
        // Held: the writer reaches it by name, nobody can put another file in its place.
        std::fs::write(&temp, b"frames").unwrap();
        if cfg!(windows) {
            assert!(std::fs::remove_file(&temp).is_err());
            assert!(std::fs::rename(&taken, &temp).is_err());
            assert_eq!(std::fs::read(&temp).unwrap(), b"frames");
        }
        drop(held);
        // The real names differ per call.
        let (x, y) = (
            reserve_temp(&out, &FILES).unwrap().0,
            reserve_temp(&out, &FILES).unwrap().0,
        );
        assert_ne!(x, y);
        assert!(is_partial_of(&x, &out) && is_partial_of(&y, &out));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A finished temporary file for `out` with `bytes`, no longer held.
    fn finished(out: &Path, bytes: &[u8]) -> PathBuf {
        let (temp, held) = reserve_temp(out, &FILES).unwrap();
        std::fs::write(&temp, bytes).unwrap();
        drop(held);
        temp
    }

    /// The handle publishing moves the file by, as the export opens it.
    fn opened(temp: &Path) -> File {
        File::open(temp).unwrap()
    }

    #[test]
    fn publishing_replaces_only_when_asked() {
        let dir = scratch("publish");
        let out = dir.join("film.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let err = publish(&opened(&temp), &temp, &out, false, &FILES).unwrap_err();
        assert!(matches!(err, ExportError::OutputExists(_)), "{err}");
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");

        publish(&opened(&temp), &temp, &out, true, &FILES).unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!temp.exists());

        // A free name: moved, no second name left behind.
        let free = dir.join("free.mp4");
        let temp = finished(&free, b"fresh");
        publish(&opened(&temp), &temp, &free, false, &FILES).unwrap();
        assert_eq!(std::fs::read(&free).unwrap(), b"fresh");
        assert!(!temp.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn racing_publishers_never_replace_each_other() {
        let dir = scratch("race");
        let out = dir.join("film.mp4");
        for round in 0..20 {
            let temps: Vec<PathBuf> = (0..4)
                .map(|i| finished(&out, format!("{round}-{i}").as_bytes()))
                .collect();
            let wins: Vec<bool> = std::thread::scope(|s| {
                let racers: Vec<_> = temps
                    .iter()
                    .map(|t| s.spawn(|| publish(&opened(t), t, &out, false, &FILES)))
                    .collect();
                racers
                    .into_iter()
                    .map(|r| match r.join().unwrap() {
                        Ok(()) => true,
                        Err(ExportError::OutputExists(_)) => false,
                        Err(e) => panic!("{e}"),
                    })
                    .collect()
            });
            // Exactly one name went to the output; every loser still has its own file.
            assert_eq!(wins.iter().filter(|w| **w).count(), 1, "round {round}");
            let content = std::fs::read(&out).unwrap();
            for (i, (t, won)) in temps.iter().zip(&wins).enumerate() {
                let mine = format!("{round}-{i}").into_bytes();
                if *won {
                    assert_eq!(content, mine);
                    assert!(!t.exists());
                } else {
                    assert_eq!(std::fs::read(t).unwrap(), mine);
                    std::fs::remove_file(t).unwrap();
                }
            }
            std::fs::remove_file(&out).unwrap();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_errors_waiting_can_fix_are_retried() {
        let budget = Duration::from_secs(5);
        // Busy twice, then free.
        let mut tries = 0;
        let r = retry_within(budget, || {
            tries += 1;
            if tries < 3 {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(r.unwrap(), 3);
        // A sharing violation has no portable kind; it counts as busy.
        assert!(may_be_busy(&io::Error::other("in use")));
        // Answers about the file system are final at once.
        for kind in [io::ErrorKind::AlreadyExists, io::ErrorKind::NotFound] {
            let mut tries = 0;
            let r: io::Result<()> = retry_within(budget, || {
                tries += 1;
                Err(kind.into())
            });
            assert_eq!((r.unwrap_err().kind(), tries), (kind, 1));
        }
        // Busy for good: gives up once the budget is spent, not before.
        let t = Instant::now();
        let r: io::Result<()> = retry_within(Duration::from_millis(100), || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(r.is_err());
        let spent = t.elapsed();
        assert!(
            spent >= Duration::from_millis(60) && spent < Duration::from_secs(2),
            "{spent:?}"
        );
    }

    /// Opens `path` the way a player or a virus scanner may: reading, without letting
    /// anyone delete or rename it until the handle closes `after` from now.
    #[cfg(windows)]
    fn hold(path: &Path, after: Duration) -> std::thread::JoinHandle<()> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(after);
            drop(file);
        })
    }

    #[cfg(windows)]
    #[test]
    fn publishing_waits_for_a_program_holding_the_files_for_a_moment() {
        let dir = scratch("busy");
        // Replacing an output a program has open.
        let out = dir.join("film.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let held = hold(&out, Duration::from_millis(400));
        // What the plain rename did before: it fails while the file is held.
        assert!(std::fs::rename(&temp, &out).is_err());
        publish(&opened(&temp), &temp, &out, true, &FILES).unwrap();
        held.join().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"new");
        assert!(!temp.exists());

        // A temporary file held while it is deleted.
        let temp = finished(&dir.join("free.mp4"), b"stale");
        let held = hold(&temp, Duration::from_millis(400));
        assert!(std::fs::remove_file(&temp).is_err());
        remove_temp(&temp).unwrap();
        held.join().unwrap();
        assert!(!temp.exists());

        // Held longer than the wait: an error, and both files as they were.
        let out = dir.join("held.mp4");
        std::fs::write(&out, b"old").unwrap();
        let temp = finished(&out, b"new");
        let held = hold(&out, Duration::from_millis(800));
        let r = retry_within(Duration::from_millis(100), || std::fs::rename(&temp, &out));
        assert!(r.is_err());
        held.join().unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn protected_files_are_found_by_identity_not_spelling() {
        let dir = scratch("identity");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("a.mov");
        std::fs::write(&file, b"x").unwrap();
        let other = dir.join("b.mov");
        std::fs::write(&other, b"y").unwrap();
        let alias = dir.join("alias.mov");
        std::fs::write(&alias, b"x").unwrap();
        let protected = [file.clone()];

        // The platform decides what is the same file (fc-platform compares volume and file
        // numbers); here `alias.mov` stands for another name of `a.mov`.
        let identity = ExportFiles {
            same_file: |a, b| {
                let key = |p: &Path| {
                    let name = p.file_name().unwrap().to_string_lossy().to_lowercase();
                    if name == "alias.mov" {
                        "a.mov".to_string()
                    } else {
                        name
                    }
                };
                Ok(key(a) == key(b))
            },
            ..FILES
        };
        let found = |p: &Path| protected_at(p, &protected, &identity).is_some();
        assert!(found(&file));
        assert!(found(&alias), "another name of a protected file");
        assert!(!found(&other));

        // A file system that can't identify files: links resolved and compared.
        let unknown = ExportFiles {
            same_file: |_, _| Err(io::ErrorKind::Unsupported.into()),
            ..FILES
        };
        let found = |p: &Path| protected_at(p, &protected, &unknown).is_some();
        assert!(found(&dir.join("sub").join("..").join("a.mov")));
        assert!(!found(&other));

        // An output that doesn't exist only matches a missing protected file, by name.
        assert!(protected_at(&dir.join("new.mp4"), &protected, &identity).is_none());
        let missing = dir.join("offline.mov");
        let spelled = dir.join("OFFLINE.MOV");
        assert!(protected_at(&spelled, std::slice::from_ref(&missing), &identity).is_some());
        // In a folder spelled another way: folders are compared by identity.
        let around = dir.join("sub").join("..").join("Offline.mov");
        assert!(protected_at(&around, std::slice::from_ref(&missing), &FILES).is_some());
        assert!(
            protected_at(
                &dir.join("sub").join("offline.mov"),
                std::slice::from_ref(&missing),
                &FILES
            )
            .is_none()
        );
        if cfg!(windows) {
            // An extended-length spelling of a folder that doesn't exist either.
            let gone = dir.join("gone").join("offline.mov");
            let long = PathBuf::from(format!(
                r"\\?\{}",
                dir.join("GONE").join("OFFLINE.MOV").display()
            ));
            assert!(protected_at(&long, std::slice::from_ref(&gone), &FILES).is_some());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn names_without_case_match_the_way_windows_compares_them() {
        assert!(same_text_without_case("Clip.MOV", "clip.mov"));
        // One letter in upper case: the long s and s, the dotless i and i.
        assert!(same_text_without_case("ſtudio.mov", "studio.mov"));
        assert!(same_text_without_case("fıle.mov", "file.mov"));
        assert!(!same_text_without_case("clip.mov", "clap.mov"));
    }
}
