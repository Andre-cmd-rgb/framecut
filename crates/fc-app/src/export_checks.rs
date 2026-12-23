//! What Deliver checks before it exports, and the names it gives files.
//!
//! [`check`] looks at everything that can be known before the first frame renders (the name,
//! the folder and its free space, the originals, LUTs and colors the range needs) and returns
//! all problems at once, in the words the page shows. The same function answers for the page
//! as the user types, again when they press Export, and once more when a queued export's
//! turn comes. A press also has `fc-export` go through the whole range
//! ([`refusals`](crate::export_run::refusals)), which costs more: it opens every original. All of
//! this opens files and folders, so it runs on a background thread, always.
//!
//! An export never lands on another file by itself: a taken name moves to `name (2)`
//! ([`free_name`]) unless the user ticked "Replace it instead" for the file that has it
//! ([`Found`]), and a file of the project is refused either way.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;
use std::{fs, io};

use fc_catalog::identity::read_slices;
use fc_catalog::{CatalogEntry, ExportGate, FileStamp, SourceIdentity};
use fc_color::ProfileRegistry;
use fc_core::{MediaId, Time};
use fc_export::{Preset, estimated_bytes};
use fc_platform::FileId;
use fc_playback::SourceResolver;
use fc_timeline::{Clip, ClipSource, MediaRef, Sequence};

use crate::export_queue::size_label;
use crate::lut_files::lut_problem;
use crate::media::SourceState;

/// What the app knows about a source when an export is asked for.
#[derive(Debug, Clone)]
pub struct MediaFacts {
    pub name: String,
    pub path: PathBuf,
    /// Its file as it was read; nothing for one that isn't in use.
    pub read: Option<Content>,
    pub known: Known,
}

impl MediaFacts {
    /// `media` as the browser (`state`) and the catalog (`entry`) have it now.
    pub fn of(
        media: &MediaRef,
        state: Option<&SourceState>,
        entry: Option<&CatalogEntry>,
        profiles: &ProfileRegistry,
    ) -> MediaFacts {
        let known = match (state, entry) {
            // Also one that was in use and is read again: it may be another file now.
            (Some(SourceState::Checking), _) => Known::Reading,
            (Some(SourceState::Changed(_)), _) => Known::Replaced,
            (_, None) => Known::Nothing,
            (_, Some(entry)) => {
                let diagnosis = entry.profile_diagnosis(profiles);
                let why = diagnosis.explanation();
                Known::Colors {
                    gate: diagnosis.export_gate(),
                    // What the preview does about it is not what matters here.
                    why: why.split(';').next().unwrap_or_default().to_string(),
                }
            }
        };
        MediaFacts {
            name: crate::project_file::name_of(&media.path),
            path: media.path.clone(),
            read: entry.map(|e| Content {
                stamp: e.original.stamp,
                identity: e.identity().cloned(),
            }),
            known,
        }
    }

    /// Whether another file took the place of the one that was read. Asks the disk.
    fn is_replaced(&self) -> bool {
        self.known == Known::Replaced
            || self
                .read
                .as_ref()
                .is_some_and(|c| c.is_replaced_at(&self.path))
    }

    /// Whether an export can read it: it is there and still what was read. Asks the disk.
    pub fn is_usable(&self) -> bool {
        matches!(self.known, Known::Colors { .. }) && self.path.is_file() && !self.is_replaced()
    }
}

/// What tells a source's file from another one at its path.
#[derive(Debug, Clone)]
pub struct Content {
    stamp: FileStamp,
    identity: Option<SourceIdentity>,
}

impl Content {
    /// Whether the file at `path` has other content. Its size and time say so in one look;
    /// only one that differs is opened, and only its ends are read.
    fn is_replaced_at(&self, path: &Path) -> bool {
        if FileStamp::read(path).is_ok_and(|now| now == self.stamp) {
            return false;
        }
        // One that can't be read is not another one: the export says what is wrong with it.
        self.identity
            .as_ref()
            .is_some_and(|i| read_slices(path).is_ok_and(|now| !i.same_slices(&now)))
    }
}

/// What reading the source told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Known {
    /// It is still being read.
    Reading,
    /// It could not be read (or isn't there).
    Nothing,
    /// Another file is at its path.
    Replaced,
    /// How its colors convert, and why that is in doubt.
    Colors { gate: ExportGate, why: String },
}

/// The project as it was when an export was asked for. Editing goes on while the export
/// waits and renders; nothing in here changes.
#[derive(Clone)]
pub struct Snapshot {
    /// The open project's file id and generation then, to tell whether the timeline changed.
    pub file: u64,
    pub generation: u64,
    /// The time of day it was taken, `14:32`.
    pub taken: String,
    pub sequence: Arc<Sequence>,
    pub range: Range<Time>,
    /// The range is the marked one, not the entire timeline.
    pub marked: bool,
    pub resolver: Arc<dyn SourceResolver>,
    pub media: Arc<HashMap<MediaId, MediaFacts>>,
    /// Every file of the project, used by the timeline or not: an export never writes one.
    pub protected: Arc<[PathBuf]>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot")
            .field("file", &self.file)
            .field("generation", &self.generation)
            .field("range", &self.range)
            .finish_non_exhaustive()
    }
}

/// An export as asked for: what, and where to.
#[derive(Debug, Clone)]
pub struct Request {
    pub snapshot: Snapshot,
    pub preset: Preset,
    pub folder: PathBuf,
    /// Without the extension, as typed.
    pub name: String,
    /// The file the user ticked "Replace it instead" for.
    pub replace: Option<Found>,
    /// Files exports in the queue are going to write.
    pub reserved: Vec<PathBuf>,
}

/// A file as it was when the user saw it: consent to replace it is for that file only, not for
/// one another program or another export puts at its name later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    path: PathBuf,
    /// Nothing on file systems without file numbers.
    id: Option<FileId>,
    len: u64,
    modified: Option<SystemTime>,
}

impl Found {
    /// The file at `path`; nothing for folders and links, which are never replaced.
    fn at(path: &Path) -> Option<Found> {
        let meta = fs::symlink_metadata(path)
            .ok()
            .filter(fs::Metadata::is_file)?;
        Some(Found {
            path: path.to_path_buf(),
            id: FileId::of_path(path).ok(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    /// Whether `path` still is that file, unchanged. Asks the disk.
    pub fn is_at(&self, path: &Path) -> bool {
        self.path == path && Found::at(path).as_ref() == Some(self)
    }
}

/// Why an export can't go ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// No frame in the range (of the marked one, if `marked`).
    Empty {
        marked: bool,
    },
    NoName,
    LongName,
    /// A name Windows keeps for a device (`CON`, `NUL`): refused everywhere, so a file made
    /// on one system can be copied to another.
    DeviceName(String),
    Folder,
    /// The output is one of the project's own files.
    Source,
    Space {
        need: u64,
        free: u64,
    },
    /// The folder's disk has room, but not for one file this large (FAT32).
    FileSize {
        need: u64,
        largest: u64,
    },
    Reading(usize),
    Offline(Vec<String>),
    /// Other files are where these sources were.
    Replaced(Vec<String>),
    Unreadable(Vec<String>),
    SoundOnly(Vec<String>),
    /// A LUT of a grade in the range, and why it can't be used ([`lut_problem`]).
    Lut {
        name: String,
        why: &'static str,
    },
    /// A source nothing converts correctly, and why.
    Color {
        name: String,
        why: String,
    },
    /// What `fc-export` found when it went through the whole range, in its words.
    Refused(String),
}

/// `A001…C075` for `A001_06150832_C075.mov`: both ends of a long name, where camera files
/// differ.
fn short(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .map_or(name.into(), |s| s.to_string_lossy());
    let chars: Vec<char> = stem.chars().collect();
    if chars.len() <= 16 {
        return stem.into_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2026}{tail}")
}

/// `2 clips are` and up to three of `names`: `A001…C075, A001…C076, A001…C077 and 2 more`.
fn list(names: &[String]) -> String {
    let mut text = names
        .iter()
        .take(3)
        .map(|n| short(n))
        .collect::<Vec<_>>()
        .join(", ");
    if names.len() > 3 {
        text.push_str(&format!(" and {} more", names.len() - 3));
    }
    text
}

impl Problem {
    /// The sentence the page shows.
    pub fn text(&self) -> String {
        let clips = |names: &[String], one: &str, many: &str| match names.len() {
            1 => format!("1 clip {one}: {}.", list(names)),
            n => format!("{n} clips {many}: {}.", list(names)),
        };
        match self {
            Problem::Empty { marked: false } => {
                "Nothing to export: the timeline is empty.".to_string()
            }
            Problem::Empty { marked: true } => {
                "Nothing to export: there is no frame between In and Out.".to_string()
            }
            Problem::NoName => "Give the file a name.".to_string(),
            Problem::LongName => "This name is too long. Choose a shorter one.".to_string(),
            Problem::DeviceName(name) => {
                format!("Windows keeps the name \u{201c}{name}\u{201d} for itself. Choose another.")
            }
            Problem::Folder => "Can't write to this folder. Choose another.".to_string(),
            Problem::Source => {
                "That file is one of this project's sources. Choose another name.".to_string()
            }
            Problem::Space { need, free } => format!(
                "Not enough space there: the export needs about {}, and {} is free.",
                size_label(*need),
                size_label(*free)
            ),
            Problem::FileSize { need, largest } => format!(
                "Files on that disk can't be larger than {}, and the export needs about {}. \
                 Choose a folder on another disk, one that isn't formatted as FAT32.",
                size_label(*largest),
                size_label(*need)
            ),
            Problem::Reading(1) => "Still reading 1 clip\u{2026}".to_string(),
            Problem::Reading(n) => format!("Still reading {n} clips\u{2026}"),
            Problem::Offline(names) => format!(
                "{} Relink {} first.",
                clips(names, "is offline", "are offline"),
                if names.len() == 1 { "it" } else { "them" }
            ),
            Problem::Replaced(names) => format!(
                "{} Relink {} first.",
                clips(
                    names,
                    "was replaced by another file",
                    "were replaced by other files"
                ),
                if names.len() == 1 { "it" } else { "them" }
            ),
            Problem::Unreadable(names) => clips(names, "can't be read", "can't be read"),
            Problem::SoundOnly(names) => format!(
                "{} Remove {} from the video tracks.",
                clips(names, "has only sound", "have only sound"),
                if names.len() == 1 { "it" } else { "them" }
            ),
            Problem::Lut { name, why } => {
                format!("The LUT {name} {why}. Choose it again in Color.")
            }
            Problem::Color { name, why } => {
                format!(
                    "{}: {why}. Choose a color profile for it first.",
                    short(name)
                )
            }
            Problem::Refused(why) if why.ends_with(['.', '!', '?']) => why.clone(),
            Problem::Refused(why) => format!("{why}."),
        }
    }

    /// Waiting fixes it: not an error, although nothing can be exported until then.
    pub fn is_temporary(&self) -> bool {
        matches!(self, Problem::Reading(_))
    }
}

/// What [`check`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// Where the file goes, if the name and the folder are usable: never a file that is
    /// there, unless it is to be replaced.
    pub output: Option<PathBuf>,
    /// The name is taken, by a file or by an export in the queue.
    pub taken: Option<Taken>,
    /// The file that has the name, if it is one that can be replaced.
    pub there: Option<Found>,
    /// `output` is that file: the user said to replace it.
    pub replaces: bool,
    /// Everything that stops the export.
    pub problems: Vec<Problem>,
    /// Clips whose colors are an assumption: worth saying, no reason to stop.
    pub assumed: Vec<String>,
    /// About how large the file gets.
    pub size: u64,
}

impl Checked {
    /// Sources aren't there or are other files: the media browser may not know yet.
    pub fn misses_sources(&self) -> bool {
        self.problems
            .iter()
            .any(|p| matches!(p, Problem::Offline(_) | Problem::Replaced(_)))
    }
}

/// Who has the name the user chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// Something in the folder: a file, which can be replaced ([`Checked::there`]), or a folder.
    File,
    /// An export that didn't write its file yet.
    Queue,
}

// ----- Names ---------------------------------------------------------------------------

/// The longest name, in UTF-8 bytes and without extension. File systems take 255 for the
/// whole name, and ` (2)`, the extension and the name of the unfinished file need some.
const MAX_NAME: usize = 200;

/// Whether a file name can hold `c` on every system (Windows refuses the most).
pub fn allowed_in_name(c: char) -> bool {
    !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

/// `text` with everything a file name can't hold replaced, at most as long as one can be.
fn clean(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        let c = if allowed_in_name(c) { c } else { '-' };
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    out.trim_end_matches([' ', '.']).to_string()
}

/// The name an export gets until the user types one: `{project} — {sequence}`.
pub fn default_name(project: &str, sequence: &str) -> String {
    let name = match (project.trim(), sequence.trim()) {
        (p, "") => p.to_string(),
        ("", s) => s.to_string(),
        (p, s) => format!("{p} \u{2014} {s}"),
    };
    let name = clean(&name);
    if name.is_empty() || is_device(&name) {
        "Export".to_string()
    } else {
        name
    }
}

/// Whether Windows takes `name` for a device, whatever its case and extension.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|p| {
            upper
                .strip_prefix(p)
                .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
        })
}

/// The name to use for what the user typed: without spaces around it and without the
/// extension, if they typed that too.
fn typed_name(typed: &str, extension: &str) -> Result<String, Problem> {
    let mut name = typed.trim();
    if let Some((stem, ext)) = name.rsplit_once('.')
        && ext.eq_ignore_ascii_case(extension)
    {
        name = stem.trim_end();
    }
    if name.is_empty() || name.chars().all(|c| c == '.') {
        Err(Problem::NoName)
    } else if name.len() > MAX_NAME {
        Err(Problem::LongName)
    } else if is_device(name) {
        Err(Problem::DeviceName(name.to_string()))
    } else {
        Ok(clean(name))
    }
}

/// `folder/name.extension`, or the first of `name (2).extension`, `name (3).extension`...
/// that isn't `taken`.
fn free_name(
    folder: &Path,
    name: &str,
    extension: &str,
    taken: impl Fn(&Path) -> io::Result<bool>,
) -> io::Result<PathBuf> {
    for n in 1..=9999 {
        let path = folder.join(match n {
            1 => format!("{name}.{extension}"),
            n => format!("{name} ({n}).{extension}"),
        });
        if !taken(&path)? {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "every numbered name is taken",
    ))
}

/// Whether something is at `path`, a link that leads nowhere included.
fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether `a` and `b` are one name in one folder, in any case and however the folder is
/// spelled.
fn same_place(a: &Path, b: &Path) -> bool {
    let (Some(an), Some(bn)) = (a.file_name(), b.file_name()) else {
        return false;
    };
    let (an, bn) = (an.to_string_lossy(), bn.to_string_lossy());
    if an.to_lowercase() != bn.to_lowercase() && an.to_uppercase() != bn.to_uppercase() {
        return false;
    }
    match (a.parent(), b.parent()) {
        (Some(a), Some(b)) => a == b || same_file(a, b),
        _ => false,
    }
}

/// Whether two paths lead to one file (or folder) that is there.
fn same_file(a: &Path, b: &Path) -> bool {
    match (FileId::of_path(a), FileId::of_path(b)) {
        (Ok(a), Ok(b)) => a == b,
        // A file system without file numbers: compare where the paths lead.
        _ => matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b),
    }
}

/// Whether `path` is one of the project's files: the same file by any name if it is there,
/// else the place of one that is offline.
pub fn is_protected(path: &Path, protected: &[PathBuf]) -> bool {
    protected.iter().any(|p| same_place(p, path))
        || (path.exists() && protected.iter().any(|p| same_file(p, path)))
}

// ----- Folder and space ------------------------------------------------------------------

/// Whether files can be created in `folder`: asks the file system by creating one (nothing
/// else tells on every system, network shares included) and removes it again.
fn can_write(folder: &Path) -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if !folder.is_dir() {
        return false;
    }
    let path = folder.join(format!(
        ".framecut-check-{:x}-{:x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    match fs::File::options().write(true).create_new(true).open(&path) {
        Ok(file) => {
            drop(file);
            if let Err(e) = fs::remove_file(&path) {
                log::warn!("cannot remove the test file {}: {e}", path.display());
            }
            true
        }
        Err(e) => {
            log::info!("cannot write to {}: {e}", folder.display());
            false
        }
    }
}

// ----- The timeline ------------------------------------------------------------------------

/// The LUT `clip` is drawn with: one turned down to nothing isn't read, so it may be gone.
fn drawn_lut(clip: &Clip) -> Option<PathBuf> {
    let grade = crate::grade::is_graded(clip).then(|| crate::grade::clip_grade(clip))?;
    grade.lut.filter(|_| grade.lut_strength > 0.0)
}

/// The sources (and whether each is seen, not only heard) and LUTs the frames and sound of a
/// range need, each once, in the order they come up: what is covered or outside the range
/// doesn't count.
fn used(sequence: &Sequence, range: &Range<Time>) -> (Vec<(MediaId, bool)>, Vec<PathBuf>) {
    let rate = sequence.frame_rate();
    let (mut media, mut luts) = (Vec::new(), Vec::new());
    let (mut seen, mut clips) = (HashSet::new(), HashSet::new());
    let mut layers = Vec::new();
    let frames = sequence.frame_range(range.clone());
    // Past the last clip there is only black.
    for frame in frames.start..frames.end.min(sequence.frames()) {
        sequence.composite_into(rate.time_of_frame(frame), &mut layers);
        for layer in layers.iter().flat_map(|l| l.clips()) {
            if !clips.insert(layer.clip) {
                continue;
            }
            if let ClipSource::Media(id) = layer.source
                && seen.insert(id)
            {
                media.push((id, true));
            }
            if let Some(clip) = sequence.clip(layer.clip)
                && let Some(lut) = drawn_lut(clip)
                && !luts.contains(&lut)
            {
                luts.push(lut);
            }
        }
    }
    for part in sequence.audio_parts(range.clone()) {
        if seen.insert(part.media) {
            media.push((part.media, false));
        }
    }
    (media, luts)
}

/// Answers that are worth keeping between checks.
#[derive(Debug, Default)]
pub struct CheckCache {
    /// The last folder files could be created in. One that refused is asked again: its drive
    /// may be back.
    folder: Option<PathBuf>,
    /// Why a LUT can't be used (nothing: it can), for the version of the file read.
    luts: HashMap<PathBuf, (FileStamp, Option<&'static str>)>,
}

impl CheckCache {
    fn lut_problem(&mut self, path: &Path) -> Option<&'static str> {
        let stamp = FileStamp::read(path).ok();
        if let Some((seen, why)) = self.luts.get(path)
            && stamp == Some(*seen)
        {
            return *why;
        }
        let why = lut_problem(path);
        if let Some(stamp) = stamp {
            self.luts.insert(path.to_path_buf(), (stamp, why));
        }
        why
    }

    fn can_write(&mut self, folder: &Path, fresh: bool) -> bool {
        if !fresh && self.folder.as_deref() == Some(folder) && folder.is_dir() {
            return true;
        }
        let ok = can_write(folder);
        self.folder = ok.then(|| folder.to_path_buf());
        ok
    }
}

/// Everything that can be known about `request` before it renders. Reads files and folders:
/// call it off the UI thread. `fresh` asks the folder again even if the last check did (the
/// user pressed Export, or the export is about to start).
pub fn check(request: &Request, cache: &mut CheckCache, fresh: bool) -> Checked {
    let snapshot = &request.snapshot;
    let mut problems = Vec::new();
    let rate = snapshot.sequence.frame_rate();
    let frames = snapshot.sequence.frame_range(snapshot.range.clone());
    let length = rate.time_of_frame((frames.end - frames.start).max(0));
    let size = estimated_bytes(&request.preset.writer_spec(rate), length);

    let mut at = Place::default();
    let name = typed_name(&request.name, request.preset.extension());
    let writable = cache.can_write(&request.folder, fresh);
    match name {
        Err(problem) => problems.push(problem),
        // Nothing to look for in a folder that isn't there.
        Ok(_) if !writable => {}
        Ok(name) => match place(request, &name) {
            Ok(place) => at = place,
            Err(problem) => problems.push(problem),
        },
    }
    if !writable {
        problems.push(Problem::Folder);
    } else {
        problems.extend(disk_problem(
            size,
            &request.folder,
            fc_platform::free_space,
            fc_platform::largest_file,
        ));
    }

    if frames.is_empty() {
        problems.push(Problem::Empty {
            marked: snapshot.marked && snapshot.sequence.duration() > Time::ZERO,
        });
    }
    let (media, luts) = used(&snapshot.sequence, &snapshot.range);
    let mut assumed = Vec::new();
    let mut reading = 0;
    let (mut offline, mut replaced) = (Vec::new(), Vec::new());
    let (mut unreadable, mut sound_only) = (Vec::new(), Vec::new());
    let mut colors = Vec::new();
    for (id, seen) in media {
        let Some(facts) = snapshot.media.get(&id) else {
            offline.push(id.to_string());
            continue;
        };
        let name = || facts.name.clone();
        if !facts.path.is_file() {
            offline.push(name());
            continue;
        }
        if facts.is_replaced() {
            replaced.push(name());
            continue;
        }
        match &facts.known {
            Known::Reading => reading += 1,
            Known::Nothing | Known::Replaced => unreadable.push(name()),
            // Only its sound is used.
            Known::Colors { .. } if !seen => {}
            Known::Colors { .. } if snapshot.resolver.original(id).is_none() => {
                sound_only.push(name());
            }
            Known::Colors { gate, why } => match gate {
                ExportGate::Allow => {}
                ExportGate::Warn => assumed.push(name()),
                ExportGate::Block => colors.push(Problem::Color {
                    name: name(),
                    why: why.clone(),
                }),
            },
        }
    }
    if !offline.is_empty() {
        problems.push(Problem::Offline(offline));
    }
    if !replaced.is_empty() {
        problems.push(Problem::Replaced(replaced));
    }
    if !unreadable.is_empty() {
        problems.push(Problem::Unreadable(unreadable));
    }
    if !sound_only.is_empty() {
        problems.push(Problem::SoundOnly(sound_only));
    }
    problems.extend(colors);
    for lut in luts {
        if let Some(why) = cache.lut_problem(&lut) {
            problems.push(Problem::Lut {
                name: crate::export_queue::name_of(&lut),
                why,
            });
        }
    }
    if reading > 0 {
        problems.push(Problem::Reading(reading));
    }
    Checked {
        output: at.output,
        taken: at.taken,
        there: at.there,
        replaces: at.replaces,
        problems,
        assumed,
        size,
    }
}

/// Why the disk `folder` is on can't take a file of `size` bytes: its room (`free`) or how large
/// it lets one file get (`largest`). The second first: making room doesn't help there.
fn disk_problem(
    size: u64,
    folder: &Path,
    free: impl Fn(&Path) -> io::Result<u64>,
    largest: impl Fn(&Path) -> io::Result<Option<u64>>,
) -> Option<Problem> {
    // An answer that fails isn't worth stopping for: the export says so if the disk fills up.
    match largest(folder) {
        Ok(Some(largest)) if largest < size => {
            return Some(Problem::FileSize {
                need: size,
                largest,
            });
        }
        Ok(_) => {}
        Err(e) => log::info!("largest file in {}: {e}", folder.display()),
    }
    match free(folder) {
        Ok(free) if free < size => return Some(Problem::Space { need: size, free }),
        Ok(_) => {}
        Err(e) => log::info!("free space of {}: {e}", folder.display()),
    }
    None
}

/// Where an export's file goes (see the fields of [`Checked`]).
#[derive(Default)]
struct Place {
    output: Option<PathBuf>,
    taken: Option<Taken>,
    there: Option<Found>,
    replaces: bool,
}

/// The file `request` writes under `name`, and who has that name.
fn place(request: &Request, name: &str) -> Result<Place, Problem> {
    let extension = request.preset.extension();
    let protected = &request.snapshot.protected;
    let wanted = request.folder.join(format!("{name}.{extension}"));
    if is_protected(&wanted, protected) {
        return Err(Problem::Source);
    }
    let there = |path: &Path| {
        exists(path).map_err(|e| {
            log::info!("cannot look for {}: {e}", path.display());
            Problem::Folder
        })
    };
    let reserved = |path: &Path| request.reserved.iter().any(|r| same_place(r, path));
    let taken = if reserved(&wanted) {
        Some(Taken::Queue)
    } else if there(&wanted)? {
        Some(Taken::File)
    } else {
        return Ok(Place {
            output: Some(wanted),
            ..Place::default()
        });
    };
    let there = Found::at(&wanted).filter(|_| taken == Some(Taken::File));
    // Another file by now, or changed since: the user didn't say to replace that.
    if there.is_some() && there == request.replace {
        return Ok(Place {
            output: Some(wanted),
            taken,
            there,
            replaces: true,
        });
    }
    let free = free_name(&request.folder, name, extension, |path| {
        Ok(reserved(path) || exists(path)? || is_protected(path, protected))
    });
    match free {
        Ok(path) => Ok(Place {
            output: Some(path),
            taken,
            there,
            replaces: false,
        }),
        Err(e) => {
            log::warn!("no free name for {}: {e}", wanted.display());
            Err(Problem::Folder)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, importer, profiles, write_clip};
    use fc_catalog::Catalog;
    use fc_color::{BitDepth, Range as SignalRange, YuvMatrix};
    use fc_core::FrameRate;
    use fc_playback::grade::GradeParams;
    use fc_playback::{AudioSource, ResolvedSource};
    use fc_power::PreviewCeiling;
    use fc_render::ColorSetup;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    const PRESET: Preset = Preset::Master4kHevc10;

    /// Knows a file for every source but those with only sound.
    #[derive(Debug, Default)]
    struct Resolver {
        silent: HashSet<MediaId>,
    }

    impl SourceResolver for Resolver {
        fn preview(&self, media: MediaId, _: PreviewCeiling) -> Option<ResolvedSource> {
            self.original(media)
        }
        fn original(&self, media: MediaId) -> Option<ResolvedSource> {
            let profiles = profiles();
            let color = ColorSetup::from_profile(
                profiles.get("rec709")?,
                Some(YuvMatrix::Bt709),
                Some(SignalRange::Limited),
                BitDepth::new(8)?,
            );
            (!self.silent.contains(&media)).then(|| ResolvedSource {
                path: "unused".into(),
                version: None,
                stream: 0,
                rotation: 0,
                color,
                start: Time::ZERO,
                rounded: None,
                audio_stream: None,
                pixel_aspect: (1, 1),
                is_proxy: false,
            })
        }
        fn unsupported_color(&self, _: MediaId) -> Option<String> {
            None
        }
        fn audio(&self, media: MediaId, original: bool) -> Option<AudioSource> {
            AudioSource::from_pictures(self, media, original)
        }
    }

    const KNOWN: Known = Known::Colors {
        gate: ExportGate::Allow,
        why: String::new(),
    };

    /// A timeline with one video track per list in `tracks` (the first at the bottom), each
    /// with clips of one second one after another, and a request to export all of it.
    struct Fixture {
        dir: TempDir,
        project: Project,
        ids: HashMap<&'static str, MediaId>,
        facts: HashMap<MediaId, MediaFacts>,
        silent: HashSet<MediaId>,
    }

    impl Fixture {
        fn new(name: &str, tracks: &[&[&'static str]]) -> Fixture {
            let dir = TempDir::new(name);
            let mut project = Project::new();
            let seq = project.add_sequence("Cut", FrameRate::FPS_24);
            let (mut ids, mut facts) = (HashMap::new(), HashMap::new());
            for clips in tracks {
                let track = project
                    .apply(
                        seq,
                        Edit::AddTrack {
                            kind: TrackKind::Video,
                            index: None,
                        },
                    )
                    .unwrap()
                    .track
                    .unwrap();
                for &file in *clips {
                    let path = dir.path().join(file);
                    let media = *ids.entry(file).or_insert_with(|| {
                        fs::write(&path, b"footage").unwrap();
                        let id = project.add_media(&path);
                        project.media_mut(id).unwrap().duration = Some(Time::from_secs_int(1));
                        id
                    });
                    facts.insert(
                        media,
                        MediaFacts {
                            name: file.into(),
                            path,
                            read: None,
                            known: KNOWN,
                        },
                    );
                    let clip = NewClip::new(media, Time::ZERO, Time::from_secs_int(1));
                    let edit = Edit::Append {
                        tracks: vec![track],
                        clip,
                    };
                    project.apply(seq, edit).unwrap();
                }
            }
            Fixture {
                dir,
                project,
                ids,
                facts,
                silent: HashSet::new(),
            }
        }

        fn know(&mut self, file: &str, known: Known) {
            self.facts.get_mut(&self.ids[file]).unwrap().known = known;
        }

        fn request(&self, name: &str) -> Request {
            let sequence = self.project.sequence(0).unwrap().clone();
            let range = Time::ZERO..sequence.duration();
            fs::create_dir_all(self.dir.path().join("out")).unwrap();
            Request {
                snapshot: Snapshot {
                    file: 1,
                    generation: 1,
                    taken: "14:32".into(),
                    sequence: Arc::new(sequence),
                    range,
                    marked: false,
                    resolver: Arc::new(Resolver {
                        silent: self.silent.clone(),
                    }),
                    media: Arc::new(self.facts.clone()),
                    protected: self.facts.values().map(|f| f.path.clone()).collect(),
                },
                preset: PRESET,
                folder: self.dir.path().join("out"),
                name: name.into(),
                replace: None,
                reserved: Vec::new(),
            }
        }
    }

    fn run(request: &Request) -> Checked {
        check(request, &mut CheckCache::default(), true)
    }

    fn texts(checked: &Checked) -> Vec<String> {
        checked.problems.iter().map(Problem::text).collect()
    }

    #[test]
    fn default_names() {
        assert_eq!(default_name("Trip", "Test cut"), "Trip \u{2014} Test cut");
        assert_eq!(default_name("Trip 1/2: \"best\"", ""), "Trip 1-2- -best-");
        assert_eq!(default_name(" ", " "), "Export");
        assert_eq!(default_name("con", ""), "Export");
        assert_eq!(default_name("Trip.", ""), "Trip");
        assert!(default_name(&"\u{e9}".repeat(300), "x").len() <= MAX_NAME);
    }

    #[test]
    fn typed_names() {
        assert_eq!(typed_name(" Trip ", "mp4").unwrap(), "Trip");
        assert_eq!(typed_name("Trip.MP4", "mp4").unwrap(), "Trip");
        assert_eq!(typed_name("Trip.mov", "mp4").unwrap(), "Trip.mov");
        assert_eq!(typed_name("v1.2", "mp4").unwrap(), "v1.2");
        assert_eq!(typed_name(".mp4", "mp4"), Err(Problem::NoName));
        assert_eq!(typed_name("  ", "mp4"), Err(Problem::NoName));
        assert_eq!(typed_name("..", "mp4"), Err(Problem::NoName));
        assert_eq!(
            typed_name(&"x".repeat(MAX_NAME + 1), "mp4"),
            Err(Problem::LongName)
        );
        for name in ["CON", "nul", "com1", "LPT9.old", "aux "] {
            assert!(
                matches!(typed_name(name, "mp4"), Err(Problem::DeviceName(_))),
                "{name}"
            );
        }
        for name in ["CONcert", "COM", "com10", "lpt0"] {
            assert!(typed_name(name, "mp4").is_ok(), "{name}");
        }
        for c in "<>:\"/\\|?*\n\0".chars() {
            assert!(!allowed_in_name(c), "{c:?}");
        }
        assert!(
            "Trip \u{2014} \u{65e5}\u{672c} (2).a'b"
                .chars()
                .all(allowed_in_name)
        );
    }

    #[test]
    fn a_taken_name_moves_to_the_next_free_one() {
        let fx = Fixture::new("free-name", &[&["a.mov"]]);
        let out = fx.dir.path().join("out");
        let mut request = fx.request("Trip");
        let checked = run(&request);
        assert_eq!(texts(&checked), [""; 0]);
        assert_eq!(checked.output, Some(out.join("Trip.mp4")));
        assert_eq!(checked.taken, None);

        fs::write(out.join("Trip.mp4"), b"an earlier export").unwrap();
        fs::write(out.join("Trip (2).mp4"), b"another").unwrap();
        // A queued export has (3), spelled its own way.
        request.reserved = vec![out.join("TRIP (3).MP4")];
        let checked = run(&request);
        assert_eq!(checked.output, Some(out.join("Trip (4).mp4")));
        assert_eq!(checked.taken, Some(Taken::File));
        assert!(checked.problems.is_empty());

        // Replacing takes the name itself, but never one a queued export writes.
        request.replace = checked.there;
        let replacing = run(&request);
        assert_eq!(replacing.output, Some(out.join("Trip.mp4")));
        assert!(replacing.replaces);
        request.reserved.push(out.join("Trip.mp4"));
        let checked = run(&request);
        assert_eq!(checked.output, Some(out.join("Trip (4).mp4")));
        assert_eq!((checked.taken, checked.there), (Some(Taken::Queue), None));
        assert!(!checked.replaces);

        // Another preset writes another file.
        request.preset = Preset::MasterProRes422Hq;
        assert_eq!(run(&request).output, Some(out.join("Trip.mov")));
        // Nothing but what was there is left in the folder.
        assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
    }

    /// "Replace it instead" is about the file on the page, not about its name.
    #[test]
    fn only_the_file_the_user_saw_is_replaced() {
        let fx = Fixture::new("replace-found", &[&["a.mov"]]);
        let out = fx.dir.path().join("out");
        let mut request = fx.request("Trip");
        let film = out.join("Trip.mp4");
        fs::write(&film, b"an earlier export").unwrap();
        request.replace = run(&request).there;
        assert!(run(&request).replaces);
        let refused = |request: &Request| {
            let checked = run(request);
            assert!(
                !checked.replaces && checked.problems.is_empty(),
                "{checked:?}"
            );
            assert_eq!(checked.taken, Some(Taken::File));
            checked.output.unwrap()
        };
        // Another export was published there meanwhile, as long as the first.
        fs::write(out.join("new"), b"a newer export...").unwrap();
        fs::rename(out.join("new"), &film).unwrap();
        assert_eq!(refused(&request), out.join("Trip (2).mp4"));
        // Written over in place.
        request.replace = run(&request).there;
        fs::write(&film, b"something else altogether").unwrap();
        assert_eq!(refused(&request), out.join("Trip (2).mp4"));
        // Another name or another preset: a file the user said nothing about.
        request.replace = run(&request).there;
        fs::write(out.join("Trip.mov"), b"a master").unwrap();
        fs::write(out.join("Film.mp4"), b"a film").unwrap();
        let mut other = request.clone();
        other.preset = Preset::MasterProRes422Hq;
        assert_eq!(refused(&other), out.join("Trip (2).mov"));
        request.name = "Film".into();
        assert_eq!(refused(&request), out.join("Film (2).mp4"));
    }

    #[test]
    fn a_folder_with_the_name_is_never_replaced() {
        let fx = Fixture::new("folder-name", &[&["a.mov"]]);
        let request = fx.request("Trip");
        fs::create_dir(fx.dir.path().join("out").join("Trip.mp4")).unwrap();
        let checked = run(&request);
        assert!(checked.output.unwrap().ends_with("Trip (2).mp4"));
        assert_eq!(checked.there, None, "nothing to offer to replace");
    }

    #[test]
    fn the_projects_own_files_are_refused() {
        let mut fx = Fixture::new("own-files", &[&["a.mp4", "b.mov"]]);
        let mut request = fx.request("a");
        request.folder = fx.dir.path().join("");
        for replace in [None, Found::at(&fx.dir.path().join("a.mp4"))] {
            request.replace = replace.clone();
            for name in ["a", "A", "a.mp4"] {
                request.name = name.into();
                let checked = run(&request);
                assert_eq!(checked.problems, [Problem::Source], "{name} {replace:?}");
                assert_eq!(checked.output, None);
            }
        }
        // By another name for the same file.
        fs::hard_link(
            fx.dir.path().join("a.mp4"),
            fx.dir.path().join("out").join("link.mp4"),
        )
        .unwrap();
        request.folder = fx.dir.path().join("out");
        request.name = "link".into();
        assert_eq!(run(&request).problems, [Problem::Source]);
        // The place of one that is offline: it may come back. (The LUT, unused here, stands
        // for files of the project no clip in the range uses.)
        fx.know("b.mov", KNOWN);
        request.snapshot.protected = [fx.dir.path().join("out").join("gone.MP4")].into();
        request.name = "Gone".into();
        assert_eq!(run(&request).problems, [Problem::Source]);
        assert_eq!(fs::read(fx.dir.path().join("a.mp4")).unwrap(), b"footage");
    }

    #[test]
    fn folders_that_cannot_be_written() {
        let fx = Fixture::new("folders", &[&["a.mov"]]);
        let mut request = fx.request("Trip");
        for folder in ["missing", "a.mov"] {
            request.folder = fx.dir.path().join(folder);
            let checked = run(&request);
            assert_eq!(checked.problems, [Problem::Folder], "{folder}");
            assert_eq!(checked.output, None);
        }
        // A folder that comes back is noticed, as is one that goes away.
        let mut cache = CheckCache::default();
        request.folder = fx.dir.path().join("usb");
        assert!(!check(&request, &mut cache, false).problems.is_empty());
        fs::create_dir(&request.folder).unwrap();
        assert!(check(&request, &mut cache, false).problems.is_empty());
        fs::remove_dir(&request.folder).unwrap();
        assert!(!check(&request, &mut cache, false).problems.is_empty());
    }

    #[test]
    fn an_empty_range_and_a_full_disk() {
        let fx = Fixture::new("range", &[&["a.mov"]]);
        let mut request = fx.request("Trip");
        request.snapshot.range = Time::ZERO..Time::ZERO;
        request.snapshot.marked = true;
        assert_eq!(run(&request).problems, [Problem::Empty { marked: true }]);
        request.snapshot.sequence = Arc::new({
            let mut p = Project::new();
            p.add_sequence("Empty", FrameRate::FPS_24);
            p.sequence(0).unwrap().clone()
        });
        for marked in [true, false] {
            request.snapshot.marked = marked;
            assert_eq!(
                texts(&run(&request)),
                ["Nothing to export: the timeline is empty."]
            );
        }

        // Ten years of 4K don't fit anywhere.
        let mut request = fx.request("Trip");
        request.snapshot.range = Time::ZERO..Time::from_secs_int(315_000_000);
        let checked = run(&request);
        assert!(
            matches!(checked.problems[..], [Problem::Space { need, free }] if need > free),
            "{checked:?}"
        );
        let text = Problem::Space {
            need: 1_234_000_000,
            free: 345_000_000,
        }
        .text();
        assert_eq!(
            text,
            "Not enough space there: the export needs about 1.2 GB, and 345 MB is free."
        );
    }

    #[test]
    fn a_film_too_large_for_one_file_on_the_disk_is_refused_before_it_starts() {
        let folder = std::env::temp_dir();
        let asked = |size, free: fn(&Path) -> io::Result<u64>, largest: fn(&Path) -> _| {
            disk_problem(size, &folder, free, largest)
        };
        let card = |_: &Path| Ok(Some(u64::from(u32::MAX)));
        let any = |_: &Path| Ok(None);
        let unknown = |_: &Path| Err(io::ErrorKind::Unsupported.into());
        // Making room would not help on a full card either.
        for free in [|_: &Path| Ok(64_000_000_000), |_: &Path| Ok(1_000)] {
            let problem = asked(9_100_000_000, free, card).unwrap();
            assert_eq!(
                problem.text(),
                "Files on that disk can't be larger than 4.3 GB, and the export needs about \
                 9.1 GB. Choose a folder on another disk, one that isn't formatted as FAT32."
            );
        }
        let room = |_: &Path| Ok(64_000_000_000);
        assert_eq!(asked(4_000_000_000, room, card), None);
        assert_eq!(asked(9_100_000_000, room, any), None);
        assert_eq!(asked(9_100_000_000, room, unknown), None);
        assert_eq!(asked(9_100_000_000, |_| unknown_space(), any), None);
        assert!(matches!(
            asked(9_100_000_000, |_| Ok(1_000), any),
            Some(Problem::Space { .. })
        ));
    }

    fn unknown_space() -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[test]
    fn only_media_the_range_shows_has_to_be_there() {
        // The second track covers the first for its first second.
        let mut fx = Fixture::new("media", &[&["covered.mov", "b.mov", "c.mov"], &["top.mov"]]);
        for file in ["covered.mov", "b.mov", "c.mov"] {
            fs::remove_file(fx.dir.path().join(file)).unwrap();
        }
        let mut request = fx.request("Trip");
        assert_eq!(
            texts(&run(&request)),
            ["2 clips are offline: b, c. Relink them first."]
        );
        request.snapshot.range = Time::ZERO..Time::from_secs_int(2);
        assert_eq!(
            texts(&run(&request)),
            ["1 clip is offline: b. Relink it first."]
        );
        request.snapshot.range = Time::ZERO..Time::from_secs_int(1);
        assert!(run(&request).problems.is_empty());

        // Everything at once, each with its own words.
        for file in ["b.mov", "c.mov"] {
            fs::write(fx.dir.path().join(file), b"back").unwrap();
        }
        fx.know("top.mov", Known::Reading);
        fx.know("b.mov", Known::Nothing);
        fx.know(
            "c.mov",
            Known::Colors {
                gate: ExportGate::Block,
                why: "tagged PQ (HDR10), which Framecut cannot convert yet".into(),
            },
        );
        let mut request = fx.request("");
        request.folder = fx.dir.path().join("missing");
        let checked = run(&request);
        assert_eq!(
            texts(&checked),
            [
                "Give the file a name.",
                "Can't write to this folder. Choose another.",
                "1 clip can't be read: b.",
                "c: tagged PQ (HDR10), which Framecut cannot convert yet. Choose a color \
                 profile for it first.",
                "Still reading 1 clip\u{2026}",
            ]
        );
        assert_eq!(
            checked.problems.iter().filter(|p| p.is_temporary()).count(),
            1
        );

        fx.know("top.mov", KNOWN);
        fx.know("b.mov", KNOWN);
        fx.know(
            "c.mov",
            Known::Colors {
                gate: ExportGate::Warn,
                why: "rec709 assumed".into(),
            },
        );
        fx.silent.insert(fx.ids["b.mov"]);
        let checked = run(&fx.request("Trip"));
        assert_eq!(checked.assumed, ["c.mov"]);
        assert_eq!(
            texts(&checked),
            ["1 clip has only sound: b. Remove it from the video tracks."]
        );
    }

    /// The catalog's entry for the file `id` of `project` is.
    fn read(project: &Project, id: MediaId) -> Catalog {
        let clip = importer().relink_clip(&project.media_ref(id).unwrap().path);
        let mut catalog = Catalog::new();
        catalog.insert(id, clip.unwrap()).unwrap();
        catalog
    }

    /// Between two looks at the sources, or while an export waits its turn.
    #[test]
    fn a_file_that_took_a_source_s_place_is_not_exported() {
        let mut fx = Fixture::new("replaced", &[&["a.mov"]]);
        let (id, path) = (fx.ids["a.mov"], fx.dir.path().join("a.mov"));
        let sample = SampleClip {
            frames: 3,
            ..SampleClip::default()
        };
        write_clip(&path, &sample);
        let catalog = read(&fx.project, id);
        let media = fx.project.media_ref(id).unwrap().clone();
        let ready = Some(&SourceState::Ready);
        let facts = MediaFacts::of(&media, ready, catalog.get(id), &profiles());
        fx.facts.insert(id, facts.clone());
        assert!(run(&fx.request("Trip")).problems.is_empty());

        // Copied back from a backup: another time, the same footage.
        let bytes = fs::read(&path).unwrap();
        let stamp = FileStamp::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, bytes).unwrap();
        assert_ne!(FileStamp::read(&path).unwrap(), stamp);
        assert!(run(&fx.request("Trip")).problems.is_empty());

        write_clip(
            &path,
            &SampleClip {
                rgb: [0.9, 0.1, 0.2],
                ..sample
            },
        );
        let checked = run(&fx.request("Trip"));
        assert_eq!(
            texts(&checked),
            ["1 clip was replaced by another file: a. Relink it first."]
        );
        assert!(checked.misses_sources() && !facts.is_usable());
    }

    #[test]
    fn a_source_is_what_the_browser_says_it_is() {
        let mut fx = Fixture::new("states", &[&["a.mov"]]);
        let (id, path) = (fx.ids["a.mov"], fx.dir.path().join("a.mov"));
        write_clip(&path, &SampleClip::default());
        let catalog = read(&fx.project, id);
        let media = fx.project.media_ref(id).unwrap().clone();
        let mut says = |state: SourceState, entry| {
            let facts = MediaFacts::of(&media, Some(&state), entry, &profiles());
            fx.facts.insert(id, facts);
            texts(&run(&fx.request("Trip")))
        };
        // It was in use and is read again, since its file changed: it may be another one.
        let reading = ["Still reading 1 clip\u{2026}"];
        assert_eq!(says(SourceState::Checking, catalog.get(id)), reading);
        assert_eq!(says(SourceState::Checking, None), reading);
        assert_eq!(
            says(SourceState::Changed(Vec::new()), None),
            ["1 clip was replaced by another file: a. Relink it first."]
        );
        assert_eq!(
            says(SourceState::Unreadable("damaged".into()), None),
            ["1 clip can't be read: a."]
        );
        assert_eq!(says(SourceState::Ready, catalog.get(id)), [""; 0]);
    }

    #[test]
    fn what_is_only_heard_needs_no_picture_and_no_colors() {
        let mut fx = Fixture::new("heard", &[&["a.mov"]]);
        let edit = Edit::AddTrack {
            kind: TrackKind::Audio,
            index: None,
        };
        let track = fx.project.apply(0, edit).unwrap().track.unwrap();
        let mut files = Vec::new();
        for file in ["music.wav", "hdr.mov", "gone.wav"] {
            let path = fx.dir.path().join(file);
            fs::write(&path, b"sound").unwrap();
            let media = fx.project.add_media(&path);
            fx.ids.insert(file, media);
            let facts = MediaFacts {
                name: file.into(),
                path: path.clone(),
                read: None,
                known: KNOWN,
            };
            fx.facts.insert(media, facts);
            let clip = NewClip::new(
                media,
                Time::ZERO,
                Time::from_ticks(1, fc_core::TimeBase::new(1, 4)),
            );
            let tracks = vec![track];
            fx.project.apply(0, Edit::Append { tracks, clip }).unwrap();
            files.push(path);
        }
        fx.silent.insert(fx.ids["music.wav"]);
        fx.know(
            "hdr.mov",
            Known::Colors {
                gate: ExportGate::Block,
                why: "tagged PQ".into(),
            },
        );
        assert!(run(&fx.request("Trip")).problems.is_empty());
        fs::remove_file(&files[2]).unwrap();
        assert_eq!(
            texts(&run(&fx.request("Trip"))),
            ["1 clip is offline: gone. Relink it first."]
        );
    }

    #[test]
    fn long_lists_of_names_are_cut() {
        let names: Vec<String> = (75..80)
            .map(|n| format!("A001_06150832_C0{n}.mov"))
            .collect();
        assert_eq!(
            Problem::Offline(names).text(),
            "5 clips are offline: A001\u{2026}C075, A001\u{2026}C076, A001\u{2026}C077 and 2 \
             more. Relink them first."
        );
    }

    #[test]
    fn luts_have_to_be_readable() {
        let mut fx = Fixture::new("luts", &[&["a.mov", "b.mov"]]);
        let lut = fx.dir.path().join("look.cube");
        let ids: Vec<_> = {
            let track = fx.project.sequence(0).unwrap().tracks().next().unwrap();
            track.clips().iter().map(|c| c.id).collect()
        };
        let grade = GradeParams {
            lut: Some(lut.clone()),
            ..Default::default()
        };
        for &clip in &ids {
            let c = fx.project.sequence(0).unwrap().clip(clip).unwrap();
            let edit = crate::grade::grade_edit(c, &grade).unwrap();
            fx.project.apply(0, edit).unwrap();
        }
        let request = fx.request("Trip");
        let mut cache = CheckCache::default();
        let mut problems = || check(&request, &mut cache, false).problems;
        let why = |p: &[Problem]| match p {
            [Problem::Lut { name, why }] => {
                assert_eq!(name, "look.cube");
                *why
            }
            p => panic!("one LUT problem for both clips, not {p:?}"),
        };
        assert_eq!(why(&problems()), "is missing");
        fs::write(&lut, "not a lut at all").unwrap();
        assert_eq!(why(&problems()), "is not a .cube LUT");
        fs::write(&lut, "LUT_1D_SIZE 2\n0 0 0\n1 1 1\n").unwrap();
        assert!(why(&problems()).contains("1D"));
        let cube: String = (0..8)
            .map(|i| format!("{} {} {}\n", i & 1, i >> 1 & 1, i >> 2))
            .collect();
        fs::write(&lut, format!("LUT_3D_SIZE 2\n{cube}")).unwrap();
        assert_eq!(problems(), []);
        assert_eq!(problems(), [], "from the cache");
        fs::remove_file(&lut).unwrap();
        assert_eq!(
            texts(&check(&request, &mut cache, false)),
            ["The LUT look.cube is missing. Choose it again in Color."]
        );

        // Turned down to nothing it isn't drawn, so nothing needs its file.
        let grade = GradeParams {
            lut_strength: 0.0,
            ..grade
        };
        for clip in ids {
            let c = fx.project.sequence(0).unwrap().clip(clip).unwrap();
            let edit = crate::grade::grade_edit(c, &grade).unwrap();
            fx.project.apply(0, edit).unwrap();
        }
        assert_eq!(texts(&run(&fx.request("Trip"))), [""; 0]);
    }
}
