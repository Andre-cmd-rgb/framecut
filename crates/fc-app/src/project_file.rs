//! The open project's file: where it is saved, whether it has unsaved changes, what the window
//! title says and where autosave writes.
//!
//! Every change to the project bumps a generation number; the file is clean when the saved
//! generation is the current one. Saving writes a copy of the project on a background thread
//! with `fc-timeline`'s safe save, so the UI never waits for the disk. Autosave runs a few
//! minutes after the first unsaved change and only then: no timer exists while the project is
//! clean or already autosaved. It writes a recovery copy in the app's data folder and never
//! overwrites the user's file behind their back.
//!
//! Text being typed into a title is no change yet: the project stays as it is until the text
//! is committed. Autosave counts it like one ([`ProjectFile::typed`]) and the copy holds it as
//! far as it was typed, so a crash doesn't take it; a copy with text the user took back goes
//! or is written again.
//!
//! A recovery copy is named after the project and its identity ([`Project::id`]):
//! `Trip-3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b.framecut`, so two untitled projects, two
//! projects with the same name and two running Framecuts never share one. Its sidecar,
//! `{copy}.json`, says which file it belongs to, which project and revision it holds
//! ([`Project::revision`]), which session wrote it ([`session`]) and what the original file
//! held then, so the next launch can offer it back ([`list_recoveries`]) and a restored
//! project still knows whether someone changed its file since.
//!
//! Only a save that holds everything in a copy, or the user's decision, deletes it. A save
//! deletes the copy this session wrote for this project ([`ProjectFile::has_copy`]), and only
//! if the copy's identity is the saved project's and its revision is not newer than the save
//! ([`save_holds`]); "Don't Save" deletes the session's own copy. A copy an earlier session or
//! another running Framecut left under the same name is never overwritten or deleted, and
//! the listing deletes none for being older than its saved file: a file's time says when it
//! was written, not what is in it.
//!
//! Several Framecuts may run at once (every project opened from the file manager starts
//! one). A running session holds a lock in the autosave folder from its first copy on, so
//! the others don't offer its copies as left behind, or let the user discard them there
//! ([`session_is_running`]). The system lets go of the lock when the session ends, also in a
//! crash, and the copies are offered from then on.
//!
//! Autosave writes a copy on a background thread while the user goes on working: a save may
//! finish, the changes may be given up or another project opened before the copy is on disk.
//! So nothing is taken for granted when the write ends ([`record_autosave`]): the copy counts
//! only if it is there as written, and it goes if a save already holds it or the user gave
//! its changes up. When Framecut ends without the user deciding (the operating system ends
//! the session), the changes no copy holds are written at once ([`RecoveryWriter::last`]).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fc_timeline::{DiskVersion, Expect, LoadLimits, Project, ProjectId, SaveOptions};
use serde::{Deserialize, Serialize};

use crate::project_save::PlatformFs;

/// Project files end in `.framecut`.
pub const EXTENSION: &str = fc_timeline::PROJECT_EXTENSION;

/// Delay from the first unsaved change to the autosave.
pub const AUTOSAVE_DELAY: Duration = Duration::from_secs(180);

/// The delay autosave waits: [`AUTOSAVE_DELAY`], or `FRAMECUT_AUTOSAVE_SECONDS` (at least one)
/// for checks that must see an autosave happen.
pub fn autosave_delay() -> Duration {
    std::env::var("FRAMECUT_AUTOSAVE_SECONDS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(AUTOSAVE_DELAY, |s| Duration::from_secs(s.max(1)))
}

/// Which project a file or a recovery copy holds, and how far into one session's edits:
/// [`Project::id`] and [`Project::revision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub id: ProjectId,
    pub revision: u64,
}

impl Snapshot {
    pub fn of(project: &Project) -> Snapshot {
        Snapshot {
            id: project.id(),
            revision: project.revision(),
        }
    }
}

/// This run of Framecut, as recovery sidecars name the session that wrote a copy: the process
/// and a random identity, so no other session (an earlier one, another instance running at
/// the same time) ever matches it.
pub fn session() -> &'static str {
    static SESSION: OnceLock<String> = OnceLock::new();
    SESSION.get_or_init(|| format!("{}-{}", std::process::id(), ProjectId::new()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectFile {
    /// Tells this open project from the next one, so a save that finishes after another
    /// project was opened never marks the new one saved.
    id: u64,
    path: Option<PathBuf>,
    name: String,
    generation: u64,
    /// The text being typed and not committed, if any, with a number of its own like a
    /// change's: always later than `generation`.
    typing: Option<u64>,
    /// The last number given to a change or to typed text. None is given twice.
    latest: u64,
    saved: u64,
    autosaved: u64,
    /// The generation this project's own recovery copy holds: the copy this session's
    /// autosave wrote at [`ProjectFile::autosave_path`], or the one the project was restored
    /// from. `None` while it has none: a file under that name is then an earlier session's,
    /// and the user's to decide about.
    copy: Option<u64>,
    /// The generation up to which the user gave the changes up ("Don't Save"), if they did.
    declined: Option<u64>,
    /// What the file at `path` held when Framecut last read or wrote it: a plain Save
    /// replaces only that version ([`fc_timeline::Expect::Unchanged`]). `None` when unknown.
    on_disk: Option<DiskVersion>,
    /// What this session's last save of the project wrote.
    last_save: Option<Snapshot>,
}

impl ProjectFile {
    /// A project that has never been saved, with nothing to save yet.
    pub fn new(name: impl Into<String>) -> ProjectFile {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        ProjectFile {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            path: None,
            name: name.into(),
            generation: 0,
            typing: None,
            latest: 0,
            saved: 0,
            autosaved: 0,
            copy: None,
            declined: None,
            on_disk: None,
            last_save: None,
        }
    }

    /// Different for every project opened or created in this run.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// A project at `path`, whose contents Framecut doesn't know.
    pub fn opened(path: PathBuf) -> ProjectFile {
        ProjectFile {
            name: name_of(&path),
            path: Some(path),
            ..ProjectFile::new("")
        }
    }

    /// A project just read from `path`, which held `on_disk`.
    pub fn loaded(path: PathBuf, on_disk: DiskVersion) -> ProjectFile {
        ProjectFile {
            on_disk: Some(on_disk),
            ..ProjectFile::opened(path)
        }
    }

    /// What the file held when Framecut last read or wrote it, if known.
    pub fn on_disk(&self) -> Option<DiskVersion> {
        self.on_disk
    }

    /// A project restored from a recovery copy: it belongs to `original` (or was never saved,
    /// then it is called `name`) and has unsaved changes. `on_disk` is what the original held
    /// when the copy's session last read or wrote it, so a save still notices a file someone
    /// changed since. The user's file is untouched until they save.
    ///
    /// The copy is not the project's own yet. Once it is at the project's
    /// [`ProjectFile::autosave_path`], [`ProjectFile::autosaved`] makes it so: it already holds
    /// the changes, and a save or "Don't Save" deletes it. A copy that can't be put there
    /// stays where it is, still offered, and the project autosaves like any other.
    pub fn restored(
        original: Option<PathBuf>,
        name: &str,
        on_disk: Option<DiskVersion>,
    ) -> ProjectFile {
        let mut file = match original {
            Some(path) => ProjectFile::opened(path),
            None => ProjectFile::new(name),
        };
        file.on_disk = on_disk;
        file.changed();
        file
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// What the project is now, the text being typed included: what a recovery copy written
    /// now holds.
    pub fn version(&self) -> u64 {
        self.typing.unwrap_or(self.generation)
    }

    fn next(&mut self) -> u64 {
        self.latest += 1;
        self.latest
    }

    /// Records a change to the project.
    pub fn changed(&mut self) {
        self.generation = self.next();
        if self.typing.is_some() {
            self.typed();
        }
    }

    /// Records a change to the text being typed, which is not in the project yet.
    pub fn typed(&mut self) {
        self.typing = Some(self.next());
    }

    /// Nothing is being typed any more: the text was committed ([`ProjectFile::changed`]
    /// recorded that) or taken back. A copy that holds text taken back is to be replaced.
    pub fn typing_ended(&mut self) {
        self.typing = None;
        if self.copy.is_some_and(|held| held > self.generation) {
            self.autosaved = self.saved;
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.generation != self.saved
    }

    /// The project as it was at `generation` (`snapshot`) is now in `path`, which holds
    /// `on_disk`. Changes made while it was being written keep the project dirty.
    pub fn saved(
        &mut self,
        generation: u64,
        path: PathBuf,
        on_disk: DiskVersion,
        snapshot: Snapshot,
    ) {
        self.saved = generation;
        self.autosaved = self.autosaved.max(generation);
        self.name = name_of(&path);
        self.path = Some(path);
        self.on_disk = Some(on_disk);
        self.last_save = Some(snapshot);
    }

    /// What this session's last save of the project wrote, if it saved it.
    pub fn last_save(&self) -> Option<Snapshot> {
        self.last_save
    }

    /// A recovery copy of `version` was written at [`ProjectFile::autosave_path`]: the file
    /// there is this project's own from now on.
    pub fn autosaved(&mut self, version: u64) {
        self.copy = Some(version);
        self.autosaved = if version > self.generation && self.typing.is_none() {
            // The text in it was taken back while it was written.
            self.saved
        } else {
            self.autosaved.max(version)
        };
    }

    /// Whether a copy of `version` holds text that is still being typed, which no save does.
    fn holds_typing(&self, version: u64) -> bool {
        self.typing.is_some() && version > self.generation
    }

    /// Whether the file at [`ProjectFile::autosave_path`] is this project's own recovery copy
    /// (see [`ProjectFile::autosaved`]). If not, a file there belongs to an earlier session
    /// and must be neither overwritten nor deleted.
    pub fn has_copy(&self) -> bool {
        self.copy.is_some()
    }

    /// After a save: whether the saved file now holds everything the project's own recovery
    /// copy does. If so the copy is forgotten, for the caller to delete. False while the copy
    /// is newer than the last save (changes autosaved while the save was written), and when
    /// the project has no copy of its own.
    pub fn take_saved_copy(&mut self) -> bool {
        // Text in it that was taken back is nobody's.
        let newest = match self.typing {
            Some(_) => u64::MAX,
            None => self.generation,
        };
        match self.copy {
            Some(held) if held.min(newest) <= self.saved => {
                self.copy = None;
                true
            }
            _ => false,
        }
    }

    /// "Don't Save": the user gave up the changes made so far. No recovery copy is owed for
    /// them any more ([`ProjectFile::needs_autosave`]), not even when Framecut quits, and the
    /// project's own copy is forgotten: true if it had one, for the caller to delete. Changes
    /// made after this get a copy again.
    pub fn take_copy(&mut self) -> bool {
        self.declined = Some(self.version());
        self.autosaved = self.autosaved.max(self.version());
        self.copy.take().is_some()
    }

    /// The project stays open after "Don't Save": what was to take its place wasn't chosen or
    /// can't be read. The changes given up for that are owed a copy again.
    pub fn keep(&mut self) {
        if self.declined.take() == Some(self.version()) {
            self.autosaved = self.saved;
        }
    }

    /// Whether the user gave up ("Don't Save") the project as it was at `version`.
    pub fn declined(&self, version: u64) -> bool {
        self.declined.is_some_and(|given_up| version <= given_up)
    }

    /// The project's recovery copy is no longer at its [`ProjectFile::autosave_path`] (the
    /// project was saved under another name while the copy held newer changes): those
    /// changes need a copy under the new name.
    fn disown_copy(&mut self) {
        self.copy = None;
        self.autosaved = self.saved;
    }

    /// Unsaved changes, or text being typed, that no recovery copy holds yet.
    pub fn needs_autosave(&self) -> bool {
        (self.is_dirty() || self.typing.is_some()) && self.version() > self.autosaved
    }

    /// `Trip* — Framecut` with unsaved changes, `Trip — Framecut` without.
    pub fn window_title(&self) -> String {
        let dirty = if self.is_dirty() { "*" } else { "" };
        format!("{}{dirty} \u{2014} Framecut", self.name)
    }

    /// `Trip.framecut`, for the save dialog.
    pub fn suggested_file_name(&self) -> String {
        format!("{}.{EXTENSION}", self.name)
    }

    /// The recovery copy in `dir` of this project, whose identity is `id`: named after the
    /// project and its identity, so two projects never share one, whatever their names.
    pub fn autosave_path(&self, dir: &Path, id: ProjectId) -> PathBuf {
        autosave_path_for(dir, &self.name, id)
    }
}

/// The recovery copy in `dir` of the project called `name` whose identity is `id`
/// ([`ProjectFile::autosave_path`]).
pub fn autosave_path_for(dir: &Path, name: &str, id: ProjectId) -> PathBuf {
    dir.join(format!("{name}-{id}.{EXTENSION}"))
}

/// `<local data dir>/Framecut/Autosave` (see `paths.rs`).
pub fn autosave_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("Autosave"))
}

/// The project name for a file: its name without the extension.
pub fn name_of(path: &Path) -> String {
    path.file_stem().map_or_else(
        || "Untitled".to_string(),
        |s| s.to_string_lossy().into_owned(),
    )
}

/// A [`DiskVersion`] as a sidecar stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StoredVersion {
    size: u64,
    hash: u64,
}

/// What a recovery copy's sidecar says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sidecar {
    /// The project file the copy belongs to; `None` if it was never saved.
    pub original: Option<PathBuf>,
    pub name: String,
    autosaved_unix: u64,
    /// Which project the copy holds; `None` in copies older builds wrote.
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    /// The copy's [`Project::revision`], counted in the session that wrote it.
    #[serde(default)]
    pub revision: u64,
    /// The session that wrote the copy ([`session`]); empty in copies older builds wrote.
    #[serde(default)]
    pub session: String,
    /// What `original` held when that session last read or wrote it.
    #[serde(default)]
    original_version: Option<StoredVersion>,
}

impl Sidecar {
    /// For a copy of `project` (at `snapshot`), belonging to `original` (which held
    /// `original_version`) or never saved and called `name`, written by `session` now.
    pub fn new(
        snapshot: Snapshot,
        original: Option<&Path>,
        name: &str,
        original_version: Option<DiskVersion>,
        session: &str,
    ) -> Sidecar {
        Sidecar {
            original: original.map(Path::to_path_buf),
            name: name.to_string(),
            autosaved_unix: unix_seconds(SystemTime::now()),
            project_id: Some(snapshot.id),
            revision: snapshot.revision,
            session: session.to_string(),
            original_version: original_version.map(|v| StoredVersion {
                size: v.size(),
                hash: v.content_hash(),
            }),
        }
    }

    /// What the original file held when the copy's session last read or wrote it.
    pub fn original_version(&self) -> Option<DiskVersion> {
        self.original_version
            .map(|v| DiskVersion::from_parts(v.size, v.hash))
    }
}

/// The sidecar of the copy at `copy`, if it has a readable one.
pub fn read_sidecar(copy: &Path) -> Option<Sidecar> {
    let bytes = fs::read(sidecar_path(copy)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Writes the sidecar of the copy at `copy`.
pub fn write_sidecar(copy: &Path, sidecar: &Sidecar) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(sidecar).map_err(std::io::Error::other)?;
    write_atomic(&sidecar_path(copy), &json)
}

/// Whether the copy at `copy` was written by `session`, so that session may replace it.
pub fn written_by(copy: &Path, session: &str) -> bool {
    read_sidecar(copy).is_some_and(|s| s.session == session)
}

/// Whether a save that wrote `saved` holds everything in the copy `sidecar` describes, so
/// the copy may go: the same session wrote both (revisions count per session), the copy is
/// of the saved project (`saved.id`, or `was`, the identity the project had before a Save As
/// gave the file a new one), and the save is not older than the copy.
pub fn save_holds(sidecar: &Sidecar, saved: Snapshot, was: ProjectId, session: &str) -> bool {
    sidecar.session == session
        && sidecar
            .project_id
            .is_some_and(|id| id == saved.id || id == was)
        && saved.revision >= sidecar.revision
}

/// Suffix of copies the user discarded, deleted at the next launch.
pub const DISCARDED: &str = "discarded";

/// `{copy}.json`: `Trip-3f2a….framecut.json`.
pub fn sidecar_path(copy: &Path) -> PathBuf {
    with_suffix(copy, "json")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

fn unix_seconds(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Writes `bytes` to `path` through a temporary file and a rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = with_suffix(path, "tmp");
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// Autosave: writes `project` to the recovery copy `copy`, creating the folder, with its
/// sidecar (`sidecar`, see [`Sidecar::new`]). The sidecar goes first: a copy is never newer
/// than its sidecar says, so a save never takes it for one it holds when it isn't. The copy
/// replaces only a project (never anything else under its name) and keeps no backup.
pub fn write_recovery(project: &Project, copy: &Path, sidecar: &Sidecar) -> Result<(), String> {
    if let Some(dir) = copy.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)
            .map_err(|e| format!("can't create the folder {}: {e}", dir.display()))?;
    }
    write_sidecar(copy, sidecar).map_err(|e| e.to_string())?;
    let platform = PlatformFs::default();
    let options = SaveOptions::new(Expect::AnyProject)
        .without_backup()
        .with_fs(&platform);
    project
        .save_with(copy, options)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// One session's writes of recovery copies, one at a time: autosave's, on a background
/// thread, and the last one, on the thread that quits ([`RecoveryWriter::last`]). The last
/// write waits for one in progress and lets none follow, so an autosave that started earlier
/// with an older version of the project never replaces what the last one wrote.
///
/// From its first copy on it also holds the session's lock in the autosave folder
/// ([`RecoveryWriter::hold_session`]), which tells other running Framecuts that this
/// session's copies are not ones Framecut closed on ([`session_is_running`]).
#[derive(Debug, Clone, Default)]
pub struct RecoveryWriter {
    /// Held while a copy is written; true once the last one was.
    closed: Arc<Mutex<bool>>,
    /// The session's lock file, held open (and locked) until the session ends.
    running: Arc<Mutex<Option<fs::File>>>,
}

impl RecoveryWriter {
    /// Autosave: [`write_recovery`]. `Ok(false)` if nothing was written, because the last
    /// copy already was (Framecut is quitting).
    pub fn write(&self, project: &Project, copy: &Path, sidecar: &Sidecar) -> Result<bool, String> {
        let closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Ok(false);
        }
        if let Some(dir) = copy.parent() {
            self.hold_session(dir, &sidecar.session);
        }
        write_recovery(project, copy, sidecar).map(|()| true)
    }

    /// Marks `session`, the running one, as running for other Framecuts that look into
    /// `dir`, the autosave folder: locks its lock file there until this writer goes (the
    /// session ends, however it ends). Does nothing if it is already held. Without the
    /// lock (a file system that has none) the session's copies look like an ended session's
    /// to them, which is how every copy looked before.
    pub fn hold_session(&self, dir: &Path, session: &str) {
        let mut running = self.running.lock().unwrap_or_else(|e| e.into_inner());
        if running.is_none() {
            match lock_session(dir, session) {
                Ok(file) => *running = Some(file),
                Err(e) => log::warn!("other Framecuts won't know this session is running: {e}"),
            }
        }
    }

    /// Runs `write`, the session's last write of a recovery copy, once any autosave in
    /// progress has finished; no [`RecoveryWriter::write`] runs after it.
    pub fn last<R>(&self, write: impl FnOnce() -> R) -> R {
        let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        *closed = true;
        write()
    }
}

/// How long a file in the autosave folder is left alone by another Framecut's tidying: a
/// running session may be in the middle of writing what belongs with it.
const SETTLED: Duration = Duration::from_secs(60);

/// Whether the file at `path` was last written at least [`SETTLED`] ago.
fn settled(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= SETTLED))
}

/// The lock file of `session` in `dir`, the autosave folder: `session-<session>.lock`.
/// `None` for a name that is not a session's (sidecars are files anyone can write): only
/// letters, digits and hyphens make one.
fn session_lock_path(dir: &Path, session: &str) -> Option<PathBuf> {
    let named = !session.is_empty()
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    named.then(|| dir.join(format!("session-{session}.lock")))
}

/// Creates `session`'s lock file in `dir` and locks it. The lock lasts while the returned
/// file is open, and the system lets go of it when the process ends, crash or not.
fn lock_session(dir: &Path, session: &str) -> std::io::Result<fs::File> {
    let path = session_lock_path(dir, session)
        .ok_or_else(|| std::io::Error::other("not a session name"))?;
    fs::create_dir_all(dir)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(std::io::ErrorKind::WouldBlock.into()),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `session`, which wrote a recovery copy in `dir`, is a Framecut that is still
/// running: it holds its lock there ([`RecoveryWriter::hold_session`]). Its copies are its
/// own safety net, not something Framecut closed on, so another running Framecut neither
/// offers nor discards them. A session that names no lock (older builds), whose lock file
/// is gone or can be taken, or on a file system without locks, counts as ended.
pub fn session_is_running(dir: &Path, session: &str) -> bool {
    let Some(path) = session_lock_path(dir, session) else {
        return false;
    };
    let Ok(file) = fs::OpenOptions::new().write(true).open(path) else {
        return false;
    };
    matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock))
}

/// Deletes a recovery copy and its sidecar (after a save, or "Don't Save").
pub fn remove_recovery(copy: &Path) {
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(sidecar_path(copy));
}

/// Whether the file at `copy` is the recovery copy `session` wrote of the project at
/// `wrote`: it is there, and its sidecar says so.
pub fn is_copy_of(copy: &Path, wrote: Snapshot, session: &str) -> bool {
    copy.is_file()
        && read_sidecar(copy).is_some_and(|s| {
            s.session == session && s.project_id == Some(wrote.id) && s.revision == wrote.revision
        })
}

/// Deletes the copy at `copy` if it is the one `session` wrote of the project at `wrote`
/// ([`is_copy_of`]): an autosave finished after the user saved or gave up that project's
/// changes and left it, so the copy is not one Framecut closed on.
pub fn remove_copy_of(copy: &Path, wrote: Snapshot, session: &str) {
    if is_copy_of(copy, wrote, session) {
        remove_recovery(copy);
    }
}

/// Where this session keeps recovery copies, for the bookkeeping after a save.
#[derive(Debug, Clone, Copy)]
pub struct Copies<'a> {
    /// The autosave folder; `None` without one.
    pub dir: Option<&'a Path>,
    /// This session ([`session`]).
    pub session: &'a str,
    /// An autosave is writing the project's copy right now.
    pub writing: bool,
}

/// A save of `file` as it was at `generation` reached `path`, which now holds `on_disk` and
/// `saved` (the project had the identity `was` before; a Save As gives the copy a new one):
/// records it, and deletes the project's own recovery copy in `copies.dir` once the saved
/// file holds everything in it ([`save_holds`], for `copies.session`).
///
/// Only the copy this session wrote goes ([`ProjectFile::has_copy`]). A copy an earlier
/// session left under the same name, which the recovery bar offers, is not this project's
/// and stays until the user decides about it there. Saved under a new name while its copy
/// holds newer changes, the project leaves that copy under the old name (to be offered if
/// Framecut ends first) and needs a new one.
///
/// While an autosave is writing the copy (`copies.writing`) nothing is deleted here: the file
/// under the copy's name is about to be replaced by a newer one, and deleting by what the
/// old sidecar said could take the new copy. [`record_autosave`] looks at what is there once
/// the write has ended.
pub fn record_save(
    file: &mut ProjectFile,
    generation: u64,
    path: PathBuf,
    on_disk: DiskVersion,
    (saved, was): (Snapshot, ProjectId),
    copies: Copies<'_>,
) {
    // Under the name and identity the project had until now.
    let own = copies.dir.map(|d| file.autosave_path(d, was));
    file.saved(generation, path, on_disk, saved);
    let renamed = copies.dir.map(|d| file.autosave_path(d, saved.id)) != own;
    if copies.writing {
        if renamed && file.has_copy() {
            file.disown_copy();
        }
    } else if file.take_saved_copy() {
        if let Some(copy) = &own
            && read_sidecar(copy).is_some_and(|s| save_holds(&s, saved, was, copies.session))
        {
            remove_recovery(copy);
        }
    } else if renamed && file.has_copy() {
        file.disown_copy();
    }
}

/// An autosave of `file` as it was at `version` finished writing the project at `wrote`, with
/// the text being typed then, to `copy`, in `session`; `own` is where the project's recovery
/// copy goes now. The user went on working while it was written, so what happened meanwhile
/// decides what the copy is:
///
/// - Not there as written (a save deleted the copy it replaced, another running Framecut
///   moved it aside): nothing is recorded, and the changes still need a copy.
/// - The user gave these changes up ("Don't Save"): the copy goes.
/// - The project was saved under another name: the copy goes if that save holds it, else it
///   stays under the old name for the next launch to offer, and the project needs a new one.
/// - Otherwise it is the project's own copy from now on, deleted at once if a save that
///   finished meanwhile holds everything in it, or if all it holds besides was typed text
///   that is taken back by now.
///
/// Returns whether the changes up to `version` are safe now: in the copy, or in a saved file
/// that holds all of it.
pub fn record_autosave(
    file: &mut ProjectFile,
    version: u64,
    copy: &Path,
    wrote: Snapshot,
    own: Option<&Path>,
    session: &str,
) -> bool {
    if !is_copy_of(copy, wrote, session) {
        return false;
    }
    // Revisions only grow while a project is open, so a later save of it holds the copy,
    // also a Save As that gave the file another identity. Text is no revision until it is
    // committed.
    let saved = !file.holds_typing(version)
        && file
            .last_save()
            .is_some_and(|s| s.revision >= wrote.revision);
    if file.declined(version) {
        remove_recovery(copy);
        return false;
    }
    if own != Some(copy) {
        if saved {
            remove_recovery(copy);
        }
        return saved;
    }
    file.autosaved(version);
    if file.take_saved_copy() {
        remove_recovery(copy);
    }
    true
}

/// The project's own copy, at `copy`, goes if the saved file holds everything in it. After an
/// autosave that failed (the copy it was to replace is still there, and a save that ended
/// meanwhile left it alone, see [`record_save`]), and when typed text is taken back, which may
/// have been all the copy held besides. `now` is the open project.
pub fn remove_saved_copy(file: &mut ProjectFile, copy: &Path, now: Snapshot, session: &str) {
    // Without unsaved changes the file holds the project as it is now. Its revision can be
    // newer than the last save's: it also counts what the catalog filled in.
    let saved = match file.is_dirty() {
        true => file.last_save(),
        false => Some(now),
    };
    if file.take_saved_copy()
        && let Some(saved) = saved
        && read_sidecar(copy).is_some_and(|s| save_holds(&s, saved, saved.id, session))
    {
        remove_recovery(copy);
    }
}

/// Renames each of `pairs` whose first file exists to its second name, which must be free:
/// nothing is ever replaced. If one can't be renamed, those renamed before it are renamed
/// back, so a copy and its sidecar stay together under one name or the other.
fn rename_together(pairs: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    let mut done: Vec<&(PathBuf, PathBuf)> = Vec::new();
    for pair in pairs {
        let (from, to) = pair;
        if !from.exists() {
            continue;
        }
        if let Err(e) = fc_platform::rename_no_replace(from, to) {
            for (from, to) in done.into_iter().rev() {
                let _ = fc_platform::rename_no_replace(to, from);
            }
            return Err(e);
        }
        done.push(pair);
    }
    Ok(())
}

/// Discard: renames the copy and its sidecar with a `.discarded` suffix, so
/// [`undo_discard`] can bring them back until the next launch deletes them.
pub fn discard_recovery(copy: &Path) -> std::io::Result<()> {
    fs::metadata(copy)?;
    let sidecar = sidecar_path(copy);
    let pairs = [
        (copy.to_path_buf(), with_suffix(copy, DISCARDED)),
        (sidecar.clone(), with_suffix(&sidecar, DISCARDED)),
    ];
    // What was discarded under these names before is gone for good now.
    for (_, discarded) in &pairs {
        let _ = fs::remove_file(discarded);
    }
    rename_together(&pairs)
}

/// Where an offered copy moves when autosave needs its name:
/// `Trip-3f2a….recovered-1797516720.framecut`, next to it.
pub fn aside_path(copy: &Path, now: SystemTime) -> PathBuf {
    let stem = copy.file_stem().unwrap_or_default().to_string_lossy();
    copy.with_file_name(format!(
        "{stem}.recovered-{}.{EXTENSION}",
        unix_seconds(now)
    ))
}

/// [`aside_path`] for `now`, or for the first second after it whose name no copy or sidecar
/// has, discarded or not: a copy moved aside never takes the place of one moved before it.
pub fn free_aside_path(copy: &Path, now: SystemTime) -> PathBuf {
    let mut at = now;
    loop {
        let aside = aside_path(copy, at);
        let sidecar = sidecar_path(&aside);
        let taken = [
            with_suffix(&aside, DISCARDED),
            with_suffix(&sidecar, DISCARDED),
            sidecar,
            aside.clone(),
        ]
        .iter()
        .any(|p| p.exists());
        if !taken {
            return aside;
        }
        at += Duration::from_secs(1);
    }
}

/// Moves a recovery copy and its sidecar, discarded or not, from `from` to `to`, where
/// nothing may be: a copy already there is never replaced.
pub fn move_recovery(from: &Path, to: &Path) -> std::io::Result<()> {
    let (from_sidecar, to_sidecar) = (sidecar_path(from), sidecar_path(to));
    rename_together(&[
        (from.to_path_buf(), to.to_path_buf()),
        (with_suffix(from, DISCARDED), with_suffix(to, DISCARDED)),
        (
            with_suffix(&from_sidecar, DISCARDED),
            with_suffix(&to_sidecar, DISCARDED),
        ),
        (from_sidecar, to_sidecar),
    ])
}

/// `aside` was just moved aside from the name `copy`. If the session that wrote it is still
/// running (the project is open in two Framecuts, and each autosave finds the other's copy),
/// the copies of the project it wrote before, moved aside earlier, hold nothing it doesn't:
/// they are deleted, or one would be left behind at every autosave. Copies of sessions that
/// ended all stay for the user to decide about.
pub fn drop_older_asides(copy: &Path, aside: &Path) {
    let (Some(dir), Some(newest)) = (copy.parent(), read_sidecar(aside)) else {
        return;
    };
    let Some(id) = newest.project_id else {
        return;
    };
    if !aside.is_file() || !session_is_running(dir, &newest.session) {
        return;
    }
    let newest_is = Snapshot {
        id,
        revision: newest.revision,
    };
    let prefix = format!("{}.recovered-", name_of(copy));
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let named = entry.file_name().to_string_lossy().starts_with(&prefix)
            && path.extension().is_some_and(|e| e == EXTENSION);
        if named
            && path != aside
            && read_sidecar(&path).is_some_and(|s| save_holds(&s, newest_is, id, &newest.session))
        {
            remove_recovery(&path);
        }
    }
}

/// Brings a discarded copy and its sidecar back under their names. A copy that took the
/// name meanwhile (another running Framecut autosaved the same project) is not replaced:
/// the discarded one stays discarded, and this fails.
pub fn undo_discard(copy: &Path) -> std::io::Result<()> {
    let sidecar = sidecar_path(copy);
    let discarded = with_suffix(copy, DISCARDED);
    fs::metadata(&discarded)?;
    rename_together(&[
        (discarded, copy.to_path_buf()),
        (with_suffix(&sidecar, DISCARDED), sidecar),
    ])
}

/// A recovery copy worth offering back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    pub copy: PathBuf,
    /// The file it belongs to; `None` for a project that was never saved.
    pub original: Option<PathBuf>,
    pub name: String,
    pub autosaved: SystemTime,
    /// When the original was last saved, if it exists.
    pub saved: Option<SystemTime>,
    /// Why the copy can't be opened, if it can't.
    pub problem: Option<String>,
    /// What the original held when the copy's session last read or wrote it, if known.
    pub original_version: Option<DiskVersion>,
    /// The session that wrote the copy; empty if unknown.
    pub session: String,
}

impl Recovery {
    /// The file the copy belongs to was written after the copy. The copy may still hold
    /// changes the file doesn't (another program or session wrote the file, a sync or a
    /// checkout gave it a new time), so it is offered like any other, and says so.
    pub fn older_than_saved(&self) -> bool {
        self.saved.is_some_and(|saved| saved >= self.autosaved)
    }
}

/// The project name in a copy's file name, for copies without a readable sidecar:
/// `Trip-3f2a9c1b-5d7e-4f60-8a1b-2c3d4e5f6a7b` (named by the project's identity) and
/// `Trip-1a2b3c4d` (by its path's hash, as older builds named them) are `Trip`.
fn name_without_hash(stem: &str) -> String {
    let stem = stem.split(".recovered-").next().unwrap_or(stem);
    if let Some(split) = stem.len().checked_sub(37)
        && stem.is_char_boundary(split)
        && stem[split..].starts_with('-')
        && stem[split + 1..].parse::<ProjectId>().is_ok()
        && split > 0
    {
        return stem[..split].to_string();
    }
    match stem.rsplit_once('-') {
        Some((name, hash))
            if hash.len() == 8
                && hash.chars().all(|c| c.is_ascii_hexdigit())
                && !name.is_empty() =>
        {
            name.to_string()
        }
        _ => stem.to_string(),
    }
}

/// The recovery copies in `dir` that Framecut closed on, newest first: not those `session`
/// (the running one) wrote, nor those of another Framecut that is still running
/// ([`session_is_running`]), which are that session's own safety net.
///
/// Tidies the folder as it reads: copies the user discarded, sidecars without a copy and
/// the lock files of sessions that ended are deleted (the last two only once they are a
/// minute old: a running session writes a sidecar before its copy). No copy is: one older
/// than its saved file is listed too ([`Recovery::older_than_saved`]). Reads every copy to
/// check it opens, so call it off the UI thread.
pub fn list_recoveries(dir: &Path, session: &str) -> Vec<Recovery> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if file_name.ends_with(&format!(".{DISCARDED}")) {
            let _ = fs::remove_file(&path);
            continue;
        }
        if file_name.ends_with(&format!(".{EXTENSION}.json")) {
            let copy = path.with_extension("");
            if !copy.exists() && settled(&path) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if let Some(ended) = file_name
            .strip_prefix("session-")
            .and_then(|name| name.strip_suffix(".lock"))
        {
            if ended != session && settled(&path) && !session_is_running(dir, ended) {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if path.extension().is_none_or(|e| e != EXTENSION) || !path.is_file() {
            continue;
        }
        let writer = read_sidecar(&path).map(|s| s.session).unwrap_or_default();
        if writer == session || session_is_running(dir, &writer) {
            continue;
        }
        out.extend(recovery_for(&path, true));
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.autosaved));
    out
}

/// The recovery copy at `copy`, if there is one. Nothing is deleted: whether the copy is
/// worth keeping is the user's call. With `check`, the copy is read to see that it opens.
pub fn recovery_for(copy: &Path, check: bool) -> Option<Recovery> {
    let modified = fs::metadata(copy).and_then(|m| m.modified()).ok()?;
    let sidecar = read_sidecar(copy);
    let original = sidecar.as_ref().and_then(|s| s.original.clone());
    let saved = original
        .as_deref()
        .and_then(|o| fs::metadata(o).and_then(|m| m.modified()).ok());
    let original_version = sidecar.as_ref().and_then(Sidecar::original_version);
    let session = sidecar
        .as_ref()
        .map(|s| s.session.clone())
        .unwrap_or_default();
    let name = sidecar.map_or_else(|| name_without_hash(&name_of(copy)), |s| s.name);
    let problem = check
        .then(|| {
            Project::load_file(copy, &LoadLimits::DEFAULT)
                .err()
                .map(|e| e.to_string())
        })
        .flatten();
    Some(Recovery {
        copy: copy.to_path_buf(),
        original,
        name,
        autosaved: modified,
        saved,
        problem,
        original_version,
        session,
    })
}

/// When a copy was autosaved, as the recovery bar says it: `today 14:32`, `yesterday 22:10`,
/// else `12 Dec 09:05`, in the time zone `tz`.
pub fn autosaved_label(autosaved: SystemTime, now: SystemTime, tz: &jiff::tz::TimeZone) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let zoned = |t: SystemTime| {
        jiff::Timestamp::try_from(t)
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
            .to_zoned(tz.clone())
    };
    let (at, today) = (zoned(autosaved), zoned(now).date());
    let clock = format!("{:02}:{:02}", at.hour(), at.minute());
    if at.date() == today {
        format!("today {clock}")
    } else if today.yesterday().is_ok_and(|y| y == at.date()) {
        format!("yesterday {clock}")
    } else {
        let month = MONTHS[(at.month() as usize).clamp(1, 12) - 1];
        format!("{} {month} {clock}", at.day())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use fc_core::{FrameRate, Time};
    use fc_playback::grade::GradeParams;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

    /// A version for saves whose contents the test does not look at.
    fn v() -> DiskVersion {
        DiskVersion::from_parts(0, 0)
    }

    /// The session a test plays, and one that ended before it.
    const NOW: &str = "now";
    const EARLIER: &str = "earlier";

    fn snap(id: ProjectId, revision: u64) -> Snapshot {
        Snapshot { id, revision }
    }

    /// Autosave as the workspace runs it: a copy of `project` in `session`.
    fn autosave_copy(
        project: &Project,
        copy: &Path,
        original: Option<&Path>,
        name: &str,
        session: &str,
    ) {
        let sidecar = Sidecar::new(Snapshot::of(project), original, name, None, session);
        write_recovery(project, copy, &sidecar).unwrap();
    }

    /// Where the session `NOW` keeps its copies, while no autosave is writing one.
    fn copies(dir: &Path) -> Copies<'_> {
        Copies {
            dir: Some(dir),
            session: NOW,
            writing: false,
        }
    }

    /// The same, while an autosave is writing the project's copy.
    fn copies_while_writing(dir: &Path) -> Copies<'_> {
        Copies {
            writing: true,
            ..copies(dir)
        }
    }

    #[test]
    fn dirty_tracking_title_and_autosave_policy() {
        let id = ProjectId::new();
        let mut f = ProjectFile::new("Untitled");
        assert!(!f.is_dirty());
        assert!(!f.needs_autosave(), "nothing to autosave while clean");
        assert_eq!(f.window_title(), "Untitled \u{2014} Framecut");

        f.changed();
        assert!(f.is_dirty());
        assert_eq!(f.window_title(), "Untitled* \u{2014} Framecut");
        assert!(f.needs_autosave());
        f.autosaved(f.generation());
        assert!(f.is_dirty());
        assert!(!f.needs_autosave(), "the recovery copy is current");
        f.changed();
        assert!(f.needs_autosave());

        // A save that started before the last change leaves the project dirty.
        let started = f.generation() - 1;
        f.saved(
            started,
            PathBuf::from("C:/films/Trip.framecut"),
            v(),
            snap(id, 1),
        );
        assert_eq!(f.name(), "Trip");
        assert!(f.is_dirty());
        f.saved(
            f.generation(),
            PathBuf::from("C:/films/Trip.framecut"),
            v(),
            snap(id, 2),
        );
        assert!(!f.is_dirty());
        assert!(!f.needs_autosave());
        assert_eq!(f.window_title(), "Trip \u{2014} Framecut");
        assert_eq!(f.suggested_file_name(), "Trip.framecut");
        assert_eq!(f.last_save(), Some(snap(id, 2)));

        // Copies are named by the project's identity: two untitled projects, or two
        // projects with one name in different folders, never share one.
        let dir = Path::new("C:/data");
        let a = f.autosave_path(dir, id);
        assert!(a.starts_with(dir));
        assert_eq!(
            a.file_name().unwrap().to_string_lossy(),
            format!("Trip-{id}.framecut")
        );
        let other = ProjectFile::opened(PathBuf::from("D:/elsewhere/Trip.framecut"));
        assert_ne!(a, other.autosave_path(dir, ProjectId::new()));
        assert_eq!(
            other.autosave_path(dir, id),
            a,
            "the same project, wherever it is"
        );
        let untitled = ProjectFile::new("Untitled");
        assert_ne!(
            untitled.autosave_path(dir, ProjectId::new()),
            untitled.autosave_path(dir, ProjectId::new())
        );
        // Every project gets its own identity, so late saves can tell them apart.
        assert_ne!(ProjectFile::new("A").id(), ProjectFile::new("A").id());
        assert_eq!(f.clone().id(), f.id());
        // A plain Save replaces only the version the last save wrote.
        assert_eq!(f.on_disk(), Some(v()));
        assert_eq!(
            ProjectFile::opened(PathBuf::from("C:/a.framecut")).on_disk(),
            None
        );
        let loaded = ProjectFile::loaded(PathBuf::from("C:/a.framecut"), DiskVersion::of(b"{}"));
        assert_eq!(loaded.on_disk(), Some(DiskVersion::of(b"{}")));
        assert_eq!(loaded.name(), "a");
        // Sessions never match another run's.
        assert_eq!(session(), session());
        assert!(session().starts_with(&format!("{}-", std::process::id())));
    }

    /// Save and open through `fc-timeline`'s safe save: edits, grades and media survive.
    #[test]
    fn save_and_open_round_trip() {
        let dir = TempDir::new("save-open");
        let path = dir.path().join("Trip.framecut");

        let mut project = crate::demo::empty();
        let media = project.add_media(dir.path().join("A001.mov"));
        project.media_mut(media).unwrap().duration = Some(Time::from_secs_int(8));
        let seq = project.sequence(0).unwrap();
        let tracks: Vec<_> = [TrackKind::Video, TrackKind::Audio]
            .into_iter()
            .filter_map(|k| seq.tracks_of(k).next().map(|t| t.id()))
            .collect();
        let created = project
            .apply(
                0,
                Edit::Append {
                    tracks,
                    clip: NewClip::new(media, Time::ZERO, FrameRate::FPS_24.time_of_frame(72)),
                },
            )
            .unwrap();
        let clip = created.clips[0];
        let grade = GradeParams {
            exposure: 0.5,
            ..Default::default()
        };
        let edit =
            crate::grade::grade_edit(project.sequence(0).unwrap().clip(clip).unwrap(), &grade)
                .unwrap();
        project.apply(0, edit).unwrap();

        let mut file = ProjectFile::new("Untitled");
        file.changed();
        project.save(&path).unwrap();
        file.saved(file.generation(), path.clone(), v(), Snapshot::of(&project));
        assert!(!file.is_dirty());

        let opened = Project::load(&path).unwrap();
        let reopened = ProjectFile::opened(path.clone());
        assert_eq!(reopened.name(), "Trip");
        assert!(!reopened.is_dirty());
        assert_eq!(opened.to_json().unwrap(), project.to_json().unwrap());
        assert_eq!(opened.id(), project.id(), "the identity is saved");
        let c = opened.sequence(0).unwrap().clip(clip).unwrap();
        assert_eq!(crate::grade::clip_grade(c), grade);
        assert_eq!(
            opened.media_ref(media).unwrap().duration,
            Some(Time::from_secs_int(8))
        );

        // Saving again keeps the previous version as a backup.
        project.save(&path).unwrap();
        assert!(Project::backup_path(&path).exists());
    }

    fn set_modified(path: &Path, t: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    /// The listing offers fresh copies (saved and never saved) and unreadable ones with the
    /// reason, leaves out the running session's own, and quietly deletes discarded and
    /// orphaned files.
    #[test]
    fn recoveries_are_listed_and_the_folder_tidied() {
        let dir = TempDir::new("recoveries");
        let autosave = dir.path().join("Autosave");
        let films = dir.path().join("Films");
        fs::create_dir_all(&films).unwrap();
        let project = crate::demo::demo().project;
        let now = SystemTime::now();
        let hour = Duration::from_secs(3600);

        // Trip: saved two hours ago, autosaved an hour ago. Fresh.
        let trip = films.join("Trip.framecut");
        let on_disk = project
            .save_with(&trip, SaveOptions::new(Expect::New))
            .unwrap()
            .on_disk;
        set_modified(&trip, now - 2 * hour);
        let trip_file = ProjectFile::opened(trip.clone());
        let trip_copy = trip_file.autosave_path(&autosave, project.id());
        let sidecar = Sidecar::new(
            Snapshot::of(&project),
            Some(&trip),
            "Trip",
            Some(on_disk),
            EARLIER,
        );
        write_recovery(&project, &trip_copy, &sidecar).unwrap();
        set_modified(&trip_copy, now - hour);
        assert!(sidecar_path(&trip_copy).exists());
        assert!(
            !Project::backup_path(&trip_copy).exists(),
            "copies keep no backup"
        );
        assert_eq!(read_sidecar(&trip_copy), Some(sidecar));

        // Wedding: its file was written after its copy. The copy may still hold changes the
        // file doesn't (who wrote the file is unknown), so it is kept and says it is older.
        let wedding = films.join("Wedding.framecut");
        project.save(&wedding).unwrap();
        let wedding_copy =
            ProjectFile::opened(wedding.clone()).autosave_path(&autosave, project.id());
        autosave_copy(&project, &wedding_copy, Some(&wedding), "Wedding", EARLIER);
        set_modified(&wedding_copy, now - 3 * hour);
        set_modified(&wedding, now - hour);

        // Never saved, autosaved half an hour ago.
        let untitled = ProjectFile::new("Untitled").autosave_path(&autosave, ProjectId::new());
        autosave_copy(&project, &untitled, None, "Untitled", EARLIER);
        set_modified(&untitled, now - hour / 2);

        // A copy that doesn't open, from an older build without a sidecar.
        let broken = autosave.join("Broken-0badf00d.framecut");
        fs::write(&broken, "{ not a project").unwrap();
        set_modified(&broken, now - 4 * hour);

        // The running session's own copy is not one Framecut closed on.
        let running = ProjectFile::new("Live").autosave_path(&autosave, ProjectId::new());
        autosave_copy(&project, &running, None, "Live", NOW);

        // Leftovers: a discarded copy and a sidecar whose copy is gone.
        let gone = autosave.join("Old.framecut.discarded");
        fs::write(&gone, "x").unwrap();
        let orphan = autosave.join("Lost.framecut.json");
        fs::write(&orphan, "{}").unwrap();
        set_modified(&orphan, now - hour);
        // A sidecar just written, whose copy another running Framecut is still writing.
        let writing = autosave.join("Writing.framecut.json");
        fs::write(&writing, "{}").unwrap();

        let list = list_recoveries(&autosave, NOW);
        let names: Vec<&str> = list.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["Untitled", "Trip", "Wedding", "Broken"],
            "newest first"
        );
        let trip_row = &list[1];
        assert_eq!(trip_row.original.as_deref(), Some(trip.as_path()));
        assert_eq!(trip_row.copy, trip_copy);
        assert!(trip_row.saved.is_some());
        assert!(trip_row.problem.is_none());
        assert!(!trip_row.older_than_saved());
        assert_eq!(
            trip_row.original_version,
            Some(on_disk),
            "restores know the file"
        );
        assert_eq!(trip_row.session, EARLIER);
        assert_eq!(list[0].original, None);
        assert_eq!(list[0].saved, None);
        assert!(
            !list[0].older_than_saved(),
            "never saved: nothing to be older than"
        );
        assert!(list[3].problem.is_some(), "the broken copy says why");
        assert_eq!(list[3].original, None);
        assert!(running.exists(), "left out, not deleted");
        assert_eq!(list_recoveries(&autosave, "another").len(), 5);

        // No copy is deleted for its age: only the user decides.
        assert_eq!(list[2].copy, wedding_copy);
        assert!(list[2].older_than_saved());
        assert!(wedding_copy.exists() && sidecar_path(&wedding_copy).exists());
        assert!(wedding.exists(), "the user's file is never touched");
        assert!(!gone.exists() && !orphan.exists());
        assert!(writing.exists(), "left for its writer");
        assert!(list_recoveries(&dir.path().join("missing"), NOW).is_empty());
        // Opening the project asks about its copy the same way, and deletes nothing either.
        let again = recovery_for(&wedding_copy, false).expect("still there");
        assert!(again.older_than_saved() && again.problem.is_none());
        assert!(wedding_copy.exists());
    }

    /// Only a save that holds everything in a copy deletes it: written in the same session
    /// (revisions count per session), of the saved project, and not newer than the save.
    #[test]
    fn a_save_holds_a_copy_only_of_its_own_project_and_session() {
        let id = ProjectId::new();
        let copy = Sidecar::new(snap(id, 5), None, "Untitled", None, NOW);
        assert!(save_holds(&copy, snap(id, 5), id, NOW));
        assert!(save_holds(&copy, snap(id, 9), id, NOW));
        assert!(
            !save_holds(&copy, snap(id, 4), id, NOW),
            "the copy is newer"
        );
        assert!(
            !save_holds(&copy, snap(ProjectId::new(), 9), ProjectId::new(), NOW),
            "another project's copy"
        );
        assert!(
            !save_holds(&copy, snap(id, 9), id, EARLIER),
            "another session"
        );
        // Save As gave the file a new identity: the copy of the project it was is held.
        assert!(save_holds(&copy, snap(ProjectId::new(), 5), id, NOW));
        // A copy from an older build names no project.
        let old = Sidecar {
            project_id: None,
            ..copy.clone()
        };
        assert!(!save_holds(&old, snap(id, 9), id, NOW));
        // Its sidecar reads as before.
        let json = r#"{"original":null,"name":"Trip","autosaved_unix":1}"#;
        let parsed: Sidecar = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.project_id, None);
        assert_eq!(parsed.session, "");
        assert_eq!(parsed.original_version(), None);
        let stored = Sidecar::new(snap(id, 1), None, "T", Some(DiskVersion::of(b"x")), NOW);
        assert_eq!(stored.original_version(), Some(DiskVersion::of(b"x")));
    }

    /// A save deletes the recovery copy this session wrote, once the file holds what the copy
    /// does. A copy an earlier session left under the same name is not the project's: the
    /// recovery bar still offers it, and saving must not take that decision away.
    #[test]
    fn a_save_deletes_only_the_copy_this_session_wrote() {
        let dir = TempDir::new("own-copy");
        let autosave = dir.path().join("Autosave");
        let films = dir.path().join("Films");
        fs::create_dir_all(&films).unwrap();
        let mut project = crate::demo::demo().project;
        let id = project.id();
        let trip = films.join("Trip.framecut");
        let listed = |autosave: &Path| -> Vec<String> {
            list_recoveries(autosave, NOW)
                .into_iter()
                .map(|r| r.name)
                .collect()
        };
        // A save of the project as it is now, as the workspace records one.
        let save_now = |file: &mut ProjectFile, project: &Project, to: &Path| {
            let generation = file.generation();
            let saved = (Snapshot::of(project), project.id());
            record_save(
                file,
                generation,
                to.to_path_buf(),
                v(),
                saved,
                copies(&autosave),
            );
        };
        // An edit: the file and the project count it.
        let edit = |file: &mut ProjectFile, project: &mut Project| {
            file.changed();
            let _ = project.add_media("C:/x.mov");
        };

        // Two untitled projects never share a copy: another session's untitled project
        // crashed; this session's is saved before its first autosave.
        let crashed = ProjectFile::new("Untitled").autosave_path(&autosave, ProjectId::new());
        autosave_copy(&project, &crashed, None, "Untitled", EARLIER);
        let mut file = ProjectFile::new("Untitled");
        assert_ne!(file.autosave_path(&autosave, id), crashed);
        edit(&mut file, &mut project);
        assert!(!file.has_copy());
        project.save(&trip).unwrap();
        save_now(&mut file, &project, &trip);
        assert!(!file.is_dirty());
        assert!(crashed.exists() && sidecar_path(&crashed).exists());
        assert_eq!(listed(&autosave), ["Untitled"]);
        // "Don't Save" has nothing of this project's to delete either.
        assert!(!file.take_copy());

        // The same project's copy from an earlier session (the file reopened): saving the
        // open project leaves it, and the next launch still lists it, as older than the file.
        let own = file.autosave_path(&autosave, id);
        assert_eq!(
            own,
            ProjectFile::opened(trip.clone()).autosave_path(&autosave, id)
        );
        autosave_copy(&project, &own, Some(&trip), "Trip", EARLIER);
        set_modified(&own, SystemTime::now() - Duration::from_secs(3600));
        edit(&mut file, &mut project);
        project.save(&trip).unwrap();
        save_now(&mut file, &project, &trip);
        assert!(own.exists() && sidecar_path(&own).exists());
        let list = list_recoveries(&autosave, NOW);
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|r| r.copy == own && r.older_than_saved()));
        // Even if the session thought the copy its own, a save doesn't hold another
        // session's copy.
        file.autosaved(file.generation());
        save_now(&mut file, &project, &trip);
        assert!(own.exists(), "written by another session");
        assert!(!file.has_copy(), "and no longer taken for this project's");

        // Autosave moves that copy aside and writes the project's own, which the save that
        // holds it deletes, also while newer changes are waiting.
        let aside = aside_path(&own, UNIX_EPOCH + Duration::from_secs(1_797_516_720));
        move_recovery(&own, &aside).unwrap();
        edit(&mut file, &mut project);
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        file.autosaved(file.generation());
        assert!(file.has_copy() && !file.needs_autosave());
        let (held, held_snapshot) = (file.generation(), Snapshot::of(&project));
        edit(&mut file, &mut project);
        record_save(
            &mut file,
            held,
            trip.clone(),
            v(),
            (held_snapshot, id),
            copies(&autosave),
        );
        assert!(!own.exists() && !sidecar_path(&own).exists());
        assert!(!file.has_copy());
        assert!(file.is_dirty() && file.needs_autosave());
        assert!(
            aside.exists(),
            "the earlier session's copy is still the user's"
        );

        // A copy newer than the save (autosaved while the save was written) stays until a
        // save holds it.
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        file.autosaved(file.generation());
        record_save(
            &mut file,
            held,
            trip.clone(),
            v(),
            (held_snapshot, id),
            copies(&autosave),
        );
        assert!(own.exists() && file.has_copy());
        save_now(&mut file, &project, &trip);
        assert!(!own.exists() && !file.has_copy() && !file.is_dirty());

        // Saved under a new name while its copy holds newer changes: the copy stays under
        // the old name, no longer the project's, and the changes get a new one.
        edit(&mut file, &mut project);
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        file.autosaved(file.generation());
        let cut = films.join("Cut.framecut");
        let before = (file.generation() - 1, project.revision() - 1);
        let copy_id = ProjectId::new();
        record_save(
            &mut file,
            before.0,
            cut.clone(),
            v(),
            (snap(copy_id, before.1), id),
            copies(&autosave),
        );
        assert!(own.exists(), "it holds changes no file has");
        assert!(!file.has_copy() && file.needs_autosave());
        assert_ne!(file.autosave_path(&autosave, copy_id), own);
        // Save As that holds everything: the copy under the old name and identity goes.
        let cut_copy = file.autosave_path(&autosave, copy_id);
        project.set_id(copy_id);
        autosave_copy(&project, &cut_copy, Some(&cut), "Cut", NOW);
        file.autosaved(file.generation());
        let copy2 = ProjectId::new();
        let generation = file.generation();
        record_save(
            &mut file,
            generation,
            films.join("Cut 2.framecut"),
            v(),
            (snap(copy2, project.revision()), copy_id),
            copies(&autosave),
        );
        assert!(!cut_copy.exists(), "the save holds it");
        // "Don't Save" deletes the project's own copy and nothing else.
        project.set_id(copy2);
        autosave_copy(
            &project,
            &file.autosave_path(&autosave, copy2),
            None,
            "Cut 2",
            NOW,
        );
        file.autosaved(file.generation());
        assert!(file.take_copy());
        assert!(!file.take_copy());
        assert!(written_by(&file.autosave_path(&autosave, copy2), NOW));
        assert!(!written_by(&aside, NOW));
    }

    /// Restore opens the copy as the original file with unsaved changes; discard renames the
    /// copy so undo can bring it back, and the next launch deletes it.
    #[test]
    fn restore_points_at_the_original_and_discard_can_be_undone() {
        let original = PathBuf::from("D:/Films/Trip.framecut");
        let known = DiskVersion::of(b"{\"format_version\":\"1.3\"}");
        let mut f = ProjectFile::restored(Some(original.clone()), "Trip", Some(known));
        assert_eq!(f.path(), Some(original.as_path()));
        assert!(f.is_dirty());
        assert_eq!(
            f.on_disk(),
            Some(known),
            "a save still notices a changed file"
        );
        // Until the copy is under the project's name it stays offered, and the project
        // would get a copy of its own with the next autosave.
        assert!(f.needs_autosave() && !f.has_copy());
        f.autosaved(f.generation());
        assert!(!f.needs_autosave(), "the copy already holds it");
        assert!(
            f.has_copy(),
            "a save or Don't Save deletes it as the project's own"
        );
        assert_eq!(f.window_title(), "Trip* \u{2014} Framecut");
        let dir = Path::new("C:/data");
        let id = ProjectId::new();
        assert_eq!(
            f.autosave_path(dir, id),
            ProjectFile::opened(original).autosave_path(dir, id),
            "later autosaves update the same copy, and a save deletes it"
        );
        let never = ProjectFile::restored(None, "Untitled 2", None);
        assert_eq!(never.path(), None);
        assert_eq!(never.name(), "Untitled 2");
        assert_eq!(never.on_disk(), None);
        assert!(never.is_dirty());

        let tmp = TempDir::new("discard");
        let project = crate::demo::demo().project;
        let copy = tmp.path().join(format!("Trip-{}.framecut", project.id()));
        autosave_copy(&project, &copy, None, "Trip", EARLIER);
        discard_recovery(&copy).unwrap();
        assert!(!copy.exists() && !sidecar_path(&copy).exists());
        assert!(list_recoveries(tmp.path(), NOW).is_empty() || !copy.exists());
        // The listing above purged the discarded files; discard again and undo instead.
        autosave_copy(&project, &copy, None, "Trip", EARLIER);
        discard_recovery(&copy).unwrap();
        undo_discard(&copy).unwrap();
        assert!(copy.exists() && sidecar_path(&copy).exists());
        let list = list_recoveries(tmp.path(), NOW);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Trip");
        remove_recovery(&copy);
        assert!(list_recoveries(tmp.path(), NOW).is_empty());
        assert_eq!(name_without_hash("Trip-1a2b3c4d"), "Trip");
        assert_eq!(name_without_hash("Trip-2026"), "Trip-2026");
        assert_eq!(name_without_hash(&format!("Trip-{id}")), "Trip");
        assert_eq!(name_without_hash(&format!("My-Trip-{id}")), "My-Trip");
        assert_eq!(
            name_without_hash(&format!("Trip-{id}.recovered-1797516720")),
            "Trip"
        );
        assert_eq!(name_without_hash(&format!("-{id}")), format!("-{id}"));
    }

    /// A copy the bar offers moves aside before autosave writes its name again, and is still
    /// listed there, with its sidecar, as the same project.
    #[test]
    fn offered_copies_move_aside_for_autosave() {
        let tmp = TempDir::new("aside");
        let project = crate::demo::demo().project;
        let copy = tmp.path().join("Untitled.framecut");
        autosave_copy(&project, &copy, None, "Untitled", EARLIER);
        let aside = aside_path(&copy, UNIX_EPOCH + Duration::from_secs(1_797_516_720));
        assert_eq!(
            aside.file_name().unwrap().to_string_lossy(),
            "Untitled.recovered-1797516720.framecut"
        );
        move_recovery(&copy, &aside).unwrap();
        assert!(!copy.exists() && !sidecar_path(&copy).exists());
        assert!(aside.exists() && sidecar_path(&aside).exists());
        // Another session's autosave takes the name; both are offered at the next launch.
        autosave_copy(&project, &copy, None, "Untitled", "third");
        let list = list_recoveries(tmp.path(), NOW);
        assert_eq!(list.len(), 2);
        assert!(
            list.iter()
                .all(|r| r.name == "Untitled" && r.problem.is_none())
        );
        // A discarded copy moves with its sidecar too.
        discard_recovery(&aside).unwrap();
        let again = aside_path(&aside, UNIX_EPOCH);
        move_recovery(&aside, &again).unwrap();
        undo_discard(&again).unwrap();
        assert!(again.exists() && sidecar_path(&again).exists());
        // Autosave never writes over anything but a project under a copy's name.
        let squatter = tmp.path().join("Squatter.framecut");
        fs::write(&squatter, [0u8; 64]).unwrap();
        let sidecar = Sidecar::new(Snapshot::of(&project), None, "Squatter", None, NOW);
        assert!(write_recovery(&project, &squatter, &sidecar).is_err());
        assert_eq!(fs::read(&squatter).unwrap(), [0u8; 64]);
    }

    /// "Don't Save" gives up the changes made so far: no copy is owed for them, not even
    /// when Framecut quits; changes made after it are owed one again.
    #[test]
    fn changes_the_user_gave_up_are_owed_no_copy() {
        let mut f = ProjectFile::new("Untitled");
        f.changed();
        assert!(f.needs_autosave() && !f.declined(f.generation()));
        assert!(!f.take_copy(), "it had no copy to delete");
        assert!(f.is_dirty(), "still unsaved");
        assert!(!f.needs_autosave(), "but nothing to write when quitting");
        assert!(f.declined(f.generation()));
        f.changed();
        assert!(f.needs_autosave());
        assert!(!f.declined(f.generation()));
        assert!(f.declined(f.generation() - 1));
        // With a copy of its own: forgotten, for the caller to delete.
        f.autosaved(f.generation());
        assert!(f.take_copy() && !f.has_copy() && !f.needs_autosave());
        // It stays open after all: nothing was chosen to open instead.
        f.keep();
        assert!(f.needs_autosave() && !f.declined(f.generation()));
        f.autosaved(f.generation());
        f.keep();
        assert!(!f.needs_autosave() && f.has_copy(), "nothing was given up");
        // Saved while the other project was being chosen.
        f.take_copy();
        let path = PathBuf::from("/films/Trip.framecut");
        let on_disk = DiskVersion::of(b"");
        let wrote = Snapshot::of(&crate::demo::empty());
        f.saved(f.generation(), path, on_disk, wrote);
        f.keep();
        assert!(!f.needs_autosave());
    }

    /// Autosave writes on a background thread while the user goes on working. When the
    /// write ends, a save that finished meanwhile, a "Don't Save" or a Save As decide what
    /// the copy is; and a save never deletes the copy while it is being written.
    #[test]
    fn an_autosave_that_ends_after_a_save_or_a_decision() {
        let dir = TempDir::new("racing");
        let autosave = dir.path().join("Autosave");
        let trip = dir.path().join("Trip.framecut");
        let mut project = crate::demo::demo().project;
        let id = project.id();
        let mut file = ProjectFile::loaded(trip.clone(), v());
        let own = file.autosave_path(&autosave, id);
        // An edit: the file and the project count it. Returns what a save or an autosave
        // asked for now would write.
        let edit = |file: &mut ProjectFile, project: &mut Project| {
            file.changed();
            let _ = project.add_media("C:/x.mov");
            (file.generation(), Snapshot::of(project))
        };
        let next_launch = |autosave: &Path| list_recoveries(autosave, "the next launch").len();

        // The first autosave is on its way to disk when a save of the same changes ends:
        // the copy it leaves holds nothing the file doesn't, and goes.
        let (g1, at1) = edit(&mut file, &mut project);
        record_save(
            &mut file,
            g1,
            trip.clone(),
            v(),
            (at1, id),
            copies_while_writing(&autosave),
        );
        assert!(!file.is_dirty() && !file.has_copy());
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        assert!(record_autosave(&mut file, g1, &own, at1, Some(&own), NOW));
        assert!(!own.exists() && !sidecar_path(&own).exists());
        assert!(!file.has_copy() && !file.needs_autosave());
        assert_eq!(next_launch(&autosave), 0, "nothing left to offer");

        // The copy holds one edit; the autosave of a second is being written when a save
        // of the first ends. The save leaves the copy alone: by its old sidecar it would be
        // held, and deleting it could take the newer copy about to replace it.
        let (g2, at2) = edit(&mut file, &mut project);
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        file.autosaved(g2);
        let (g3, at3) = edit(&mut file, &mut project);
        record_save(
            &mut file,
            g2,
            trip.clone(),
            v(),
            (at2, id),
            copies_while_writing(&autosave),
        );
        assert!(own.exists() && file.has_copy() && file.is_dirty());
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        assert!(record_autosave(&mut file, g3, &own, at3, Some(&own), NOW));
        assert!(own.exists(), "it holds an edit no file has");
        assert!(file.has_copy() && !file.needs_autosave());
        assert_eq!(next_launch(&autosave), 1);
        // The save that holds it deletes it.
        record_save(
            &mut file,
            g3,
            trip.clone(),
            v(),
            (at3, id),
            copies(&autosave),
        );
        assert!(!own.exists() && !file.has_copy() && !file.is_dirty());

        // The same, but the write fails: the copy it was to replace is still there, and
        // goes once the write has ended, since the save holds it. One that holds an edit
        // the save doesn't stays.
        let (g, at) = edit(&mut file, &mut project);
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        file.autosaved(g);
        let (newer, _) = edit(&mut file, &mut project);
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert!(own.exists() && file.has_copy(), "nothing saved it yet");
        record_save(
            &mut file,
            g,
            trip.clone(),
            v(),
            (at, id),
            copies_while_writing(&autosave),
        );
        assert!(own.exists() && file.has_copy());
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert!(!own.exists() && !file.has_copy());
        assert!(file.needs_autosave(), "the newer edit is owed a copy");
        let at = Snapshot::of(&project);
        record_save(
            &mut file,
            newer,
            trip.clone(),
            v(),
            (at, id),
            copies(&autosave),
        );
        assert!(!file.is_dirty());

        // A copy that is not there as written when the write ends is not recorded: the
        // changes are still owed one. Gone...
        let (g4, at4) = edit(&mut file, &mut project);
        assert!(!record_autosave(&mut file, g4, &own, at4, Some(&own), NOW));
        assert!(file.needs_autosave() && !file.has_copy());
        // ...older than what was written...
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        let ahead = snap(id, at4.revision + 1);
        assert!(!record_autosave(
            &mut file,
            g4,
            &own,
            ahead,
            Some(&own),
            NOW
        ));
        // ...or another running Framecut's, which is never deleted either.
        autosave_copy(&project, &own, Some(&trip), "Trip", "another");
        assert!(!record_autosave(&mut file, g4, &own, at4, Some(&own), NOW));
        assert!(own.exists() && file.needs_autosave() && !file.has_copy());
        remove_copy_of(&own, at4, NOW);
        assert!(own.exists(), "not this session's to delete");

        // "Don't Save" while the copy is written: the copy goes when the write ends, so
        // the next launch offers nothing the user gave up.
        assert!(!file.take_copy());
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        assert!(!record_autosave(&mut file, g4, &own, at4, Some(&own), NOW));
        assert!(!own.exists() && !sidecar_path(&own).exists());
        assert!(!file.has_copy() && !file.needs_autosave());

        // Saved under another name (and identity) while the copy is written. The save
        // holds everything in it: the copy under the old name goes.
        let (g5, at5) = edit(&mut file, &mut project);
        let cut = dir.path().join("Cut.framecut");
        let cut_id = ProjectId::new();
        record_save(
            &mut file,
            g5,
            cut.clone(),
            v(),
            (snap(cut_id, at5.revision), id),
            copies_while_writing(&autosave),
        );
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        let cut_own = file.autosave_path(&autosave, cut_id);
        assert_ne!(cut_own, own);
        assert!(record_autosave(
            &mut file,
            g5,
            &own,
            at5,
            Some(&cut_own),
            NOW
        ));
        assert!(!own.exists() && !file.has_copy());
        // The copy holds an edit the save doesn't: it stays under the old name for the next
        // launch to offer, and the project is owed a copy under its new one.
        project.set_id(cut_id);
        let (g6, at6) = edit(&mut file, &mut project);
        let cut2_id = ProjectId::new();
        record_save(
            &mut file,
            g5,
            dir.path().join("Cut 2.framecut"),
            v(),
            (snap(cut2_id, at5.revision), cut_id),
            copies_while_writing(&autosave),
        );
        autosave_copy(&project, &cut_own, Some(&cut), "Cut", NOW);
        let cut2_own = file.autosave_path(&autosave, cut2_id);
        assert!(!record_autosave(
            &mut file,
            g6,
            &cut_own,
            at6,
            Some(&cut2_own),
            NOW
        ));
        assert!(cut_own.exists() && !file.has_copy() && file.needs_autosave());

        // The project was left (saved, or its changes given up) while its copy was written:
        // the copy this session wrote of it goes, and only that one.
        remove_copy_of(&cut_own, snap(cut_id, at6.revision + 1), NOW);
        remove_copy_of(&cut_own, at6, "another");
        assert!(cut_own.exists());
        remove_copy_of(&cut_own, at6, NOW);
        assert!(!cut_own.exists() && !sidecar_path(&cut_own).exists());
    }

    /// Text being typed is owed a copy like a change, but is none: the project is as clean as
    /// before. A copy with it goes once a file holds the committed text, or it is taken back.
    #[test]
    fn typed_text_is_autosaved_until_it_is_committed_or_taken_back() {
        let dir = TempDir::new("typing");
        let autosave = dir.path().join("Autosave");
        let trip = dir.path().join("Trip.framecut");
        let mut project = crate::demo::demo().project;
        let id = project.id();
        let mut file = ProjectFile::loaded(trip.clone(), v());
        let own = file.autosave_path(&autosave, id);
        // An autosave asked for when the file was at `version`, ending now.
        let ends = |file: &mut ProjectFile, version, project: &Project| {
            autosave_copy(project, &own, Some(&trip), "Trip", NOW);
            record_autosave(file, version, &own, Snapshot::of(project), Some(&own), NOW)
        };
        let autosave_now = |file: &mut ProjectFile, project: &Project| {
            let version = file.version();
            ends(file, version, project)
        };
        let save = |file: &mut ProjectFile, generation, project: &Project, copies| {
            let at = (Snapshot::of(project), id);
            record_save(file, generation, trip.clone(), v(), at, copies);
        };
        let offered = || list_recoveries(&autosave, "the next launch").len();

        // Typed into a project that has no changes, and typed on after the first copy.
        file.typed();
        assert!(file.needs_autosave() && !file.is_dirty());
        assert!(autosave_now(&mut file, &project));
        assert!(own.exists() && !file.needs_autosave() && !file.is_dirty());
        file.typed();
        assert!(file.needs_autosave());
        assert!(autosave_now(&mut file, &project));
        // Taken back: the file as it was opened holds all there is.
        file.typing_ended();
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert_eq!(
            (offered(), own.exists(), file.has_copy()),
            (0, false, false)
        );
        assert!(!file.needs_autosave() && !file.is_dirty());

        // Taken back while the copy is written.
        file.typed();
        let asked = file.version();
        file.typing_ended();
        assert!(ends(&mut file, asked, &project));
        assert_eq!((offered(), file.has_copy()), (0, false));

        // Committed, then saved.
        file.typed();
        assert!(autosave_now(&mut file, &project));
        file.changed();
        let _ = project.add_media("C:/x.mov");
        file.typing_ended();
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert!(own.exists(), "the text is in no file yet");
        assert!(file.needs_autosave() && file.is_dirty());
        let generation = file.generation();
        save(&mut file, generation, &project, copies(&autosave));
        assert_eq!((offered(), file.has_copy()), (0, false));

        // Typed since that save, whose revision the project still has: the save doesn't hold
        // the text, whether it or the autosave ends last.
        file.typed();
        assert!(autosave_now(&mut file, &project));
        assert!(own.exists() && !file.needs_autosave());
        save(&mut file, generation, &project, copies(&autosave));
        assert!(own.exists() && file.has_copy());
        // Something else changes under the typing.
        file.changed();
        let _ = project.add_media("C:/y.mov");
        assert!(file.needs_autosave());
        assert!(autosave_now(&mut file, &project));
        let generation = file.generation();
        save(&mut file, generation, &project, copies(&autosave));
        assert!(own.exists() && file.has_copy(), "the text is only here");
        file.typing_ended();
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert_eq!((offered(), file.has_copy()), (0, false));

        // Taken back over unsaved changes: they get a copy without the text, also when the
        // one with it was still being written, and a save takes either.
        for late in [false, true] {
            file.changed();
            let _ = project.add_media("C:/z.mov");
            assert!(autosave_now(&mut file, &project));
            file.typed();
            let asked = file.version();
            if late {
                file.typing_ended();
                assert!(ends(&mut file, asked, &project));
            } else {
                assert!(ends(&mut file, asked, &project));
                file.typing_ended();
                remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
            }
            assert!(own.exists() && file.has_copy());
            assert!(file.needs_autosave(), "late: {late}");
            let generation = file.generation();
            save(&mut file, generation, &project, copies(&autosave));
            assert_eq!((offered(), file.has_copy()), (0, false), "late: {late}");
            assert!(!file.needs_autosave());
        }

        // Saved under another name while a copy with typed text is written: the save holds
        // the project, not the text. The copy stays, and one under the new name follows.
        file.typed();
        let (asked, generation) = (file.version(), file.generation());
        let cut = dir.path().join("Cut.framecut");
        let at = Snapshot::of(&project);
        let as_cut = (snap(ProjectId::new(), at.revision), id);
        let writing = copies_while_writing(&autosave);
        record_save(&mut file, generation, cut, v(), as_cut, writing);
        autosave_copy(&project, &own, Some(&trip), "Trip", NOW);
        let new = file.autosave_path(&autosave, as_cut.0.id);
        assert!(!record_autosave(
            &mut file,
            asked,
            &own,
            at,
            Some(&new),
            NOW
        ));
        assert!(own.exists() && file.needs_autosave() && !file.has_copy());
    }

    /// The catalog fills in what it measured after a save, which counts as a revision but not
    /// as a change to save. A copy with text that is taken back then still goes.
    #[test]
    fn taken_back_text_leaves_no_copy_after_the_catalog_filled_something_in() {
        let dir = TempDir::new("typing-catalog");
        let trip = dir.path().join("Trip.framecut");
        let mut project = crate::demo::demo().project;
        let media = project.add_media("C:/x.mov");
        let mut file = ProjectFile::loaded(trip.clone(), v());
        let own = file.autosave_path(dir.path(), project.id());
        file.changed();
        let at = Snapshot::of(&project);
        let generation = file.generation();
        let copies = copies(dir.path());
        record_save(&mut file, generation, trip, v(), (at, at.id), copies);

        project.media_mut(media).unwrap().duration = Some(fc_core::Time::from_secs_int(8));
        file.typed();
        let (version, wrote) = (file.version(), Snapshot::of(&project));
        autosave_copy(&project, &own, None, "Trip", NOW);
        assert!(record_autosave(
            &mut file,
            version,
            &own,
            wrote,
            Some(&own),
            NOW
        ));
        assert!(own.exists() && file.has_copy() && !file.is_dirty());
        file.typing_ended();
        remove_saved_copy(&mut file, &own, Snapshot::of(&project), NOW);
        assert!(!own.exists() && !file.has_copy());
        assert!(list_recoveries(dir.path(), "the next launch").is_empty());
    }

    /// The last write of a session, when Framecut quits, waits for an autosave in progress,
    /// and no autosave that started earlier with an older project runs after it.
    #[test]
    fn the_last_recovery_write_is_not_replaced() {
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;

        let tmp = TempDir::new("last-write");
        let project = crate::demo::demo().project;
        let sidecar = Sidecar::new(Snapshot::of(&project), None, "Untitled", None, NOW);
        let copy = tmp.path().join("Untitled.framecut");
        let writer = RecoveryWriter::default();
        assert_eq!(writer.write(&project, &copy, &sidecar), Ok(true));
        assert!(copy.exists() && written_by(&copy, NOW));

        // One write at a time: an autosave asked for while the last write runs waits for it,
        // and then writes nothing.
        let (started, running) = mpsc::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let last = {
            let (writer, finished) = (writer.clone(), Arc::clone(&finished));
            std::thread::spawn(move || {
                writer.last(|| {
                    started.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                    finished.store(true, Ordering::SeqCst);
                    7
                })
            })
        };
        running.recv().unwrap();
        let late = tmp.path().join("Late.framecut");
        assert_eq!(writer.write(&project, &late, &sidecar), Ok(false));
        assert!(finished.load(Ordering::SeqCst), "it waited");
        assert!(!late.exists() && !sidecar_path(&late).exists());
        assert_eq!(last.join().unwrap(), 7);
    }

    /// A copy written by a Framecut that is still running is that window's safety net, not
    /// something Framecut closed on: a second Framecut (every project opened from the file
    /// manager starts one) neither offers it nor, by offering it, lets the user discard it.
    /// Once the first one ends, however it ends, the copy is offered.
    #[test]
    fn copies_of_a_running_session_are_not_offered() {
        let tmp = TempDir::new("running");
        let project = crate::demo::demo().project;
        let copy = tmp.path().join(format!("Trip-{}.framecut", project.id()));
        let other = "4242-0f0e0d0c-0b0a-4908-8706-050403020100";
        let sidecar = Sidecar::new(Snapshot::of(&project), None, "Trip", None, other);
        let running = RecoveryWriter::default();
        assert_eq!(running.write(&project, &copy, &sidecar), Ok(true));
        assert!(session_is_running(tmp.path(), other));
        assert!(list_recoveries(tmp.path(), NOW).is_empty());
        assert!(copy.exists() && sidecar_path(&copy).exists(), "left alone");
        // A copy from a session that holds no lock (it ended, or an older build wrote it)
        // is offered as before, next to it.
        let ended = tmp
            .path()
            .join(format!("Wedding-{}.framecut", ProjectId::new()));
        autosave_copy(&project, &ended, None, "Wedding", EARLIER);
        assert!(!session_is_running(tmp.path(), EARLIER));
        assert!(!session_is_running(tmp.path(), ""));
        assert!(
            !session_is_running(tmp.path(), "../4242"),
            "not a session's name"
        );
        let names = |list: Vec<Recovery>| list.into_iter().map(|r| r.name).collect::<Vec<_>>();
        assert_eq!(names(list_recoveries(tmp.path(), NOW)), ["Wedding"]);

        // The session ends (a quit, a crash: the system lets go of the lock either way).
        drop(running);
        assert!(!session_is_running(tmp.path(), other));
        let mut offered = names(list_recoveries(tmp.path(), NOW));
        offered.sort();
        assert_eq!(offered, ["Trip", "Wedding"]);
        // Its lock file is tidied away once it is old enough not to be one just made.
        let lock = tmp.path().join(format!("session-{other}.lock"));
        assert!(lock.exists(), "too new to be sure");
        set_modified(&lock, SystemTime::now() - Duration::from_secs(3600));
        assert_eq!(list_recoveries(tmp.path(), NOW).len(), 2);
        assert!(!lock.exists());
        // A running session's lock is never tidied away, however old.
        let again = RecoveryWriter::default();
        again.hold_session(tmp.path(), other);
        set_modified(&lock, SystemTime::now() - Duration::from_secs(3600));
        assert_eq!(names(list_recoveries(tmp.path(), NOW)), ["Wedding"]);
        assert!(lock.exists() && session_is_running(tmp.path(), other));
    }

    /// One project open in two Framecuts, both autosaving: each moves the other's copy aside
    /// every time. Of a running session's copies only the newest stays; an ended session's,
    /// and those of other projects, are never touched.
    #[test]
    fn copies_of_a_running_session_do_not_pile_up() {
        let tmp = TempDir::new("two-running");
        let mut project = crate::demo::demo().project;
        let copy = tmp.path().join("Trip.framecut");
        let now = UNIX_EPOCH + Duration::from_secs(1_797_516_720);
        let other = "1797516720000-4242";
        let lock = lock_session(tmp.path(), other).unwrap();
        let mut move_aside = |session: &str, change: bool| {
            if change {
                project.add_sequence("Another", fc_core::FrameRate::FPS_24);
            }
            autosave_copy(&project, &copy, None, "Trip", session);
            let aside = free_aside_path(&copy, now);
            move_recovery(&copy, &aside).unwrap();
            drop_older_asides(&copy, &aside);
            aside
        };
        let ended = [move_aside(EARLIER, false), move_aside(EARLIER, true)];
        let elsewhere = tmp.path().join("Trip.recovered-1.framecut");
        autosave_copy(&crate::demo::empty(), &elsewhere, None, "Trip", other);

        let mut last = move_aside(other, true);
        for _ in 0..3 {
            let newer = move_aside(other, true);
            assert!(newer.exists() && written_by(&newer, other));
            assert!(!last.exists() && !sidecar_path(&last).exists());
            last = newer;
        }
        assert!(ended.iter().all(|c| c.exists() && written_by(c, EARLIER)));
        assert!(elsewhere.exists(), "another project's");

        // Once it ended, everything it left is the user's to decide about.
        drop(lock);
        move_aside(other, true);
        assert!(last.exists());
    }

    /// Moving a copy aside, discarding one and bringing one back never replace another
    /// copy, and a copy and its sidecar stay together when one of them can't be renamed.
    #[test]
    fn recovery_copies_are_never_renamed_over_each_other() {
        let tmp = TempDir::new("no-replace");
        let project = crate::demo::demo().project;
        let discarded = |p: &Path| with_suffix(p, DISCARDED);

        // Undo of a discard: another running Framecut autosaved the same project meanwhile.
        // Its copy stays; the discarded one stays discarded, with its sidecar.
        let copy = tmp.path().join("Trip.framecut");
        autosave_copy(&project, &copy, None, "Trip", EARLIER);
        discard_recovery(&copy).unwrap();
        autosave_copy(&project, &copy, None, "Trip", "another");
        assert!(undo_discard(&copy).is_err());
        assert!(written_by(&copy, "another"));
        assert!(discarded(&copy).exists() && discarded(&sidecar_path(&copy)).exists());
        // Nothing to bring back, nothing to discard.
        let missing = tmp.path().join("Missing.framecut");
        assert!(undo_discard(&missing).is_err());
        assert!(discard_recovery(&missing).is_err());
        // Discarding the copy now there replaces what was discarded under the name before.
        discard_recovery(&copy).unwrap();
        assert!(!copy.exists() && !sidecar_path(&copy).exists());
        undo_discard(&copy).unwrap();
        assert!(written_by(&copy, "another"));

        // Moving aside twice in one second: the second copy gets the next free name.
        let wedding = tmp.path().join("Wedding.framecut");
        let now = UNIX_EPOCH + Duration::from_secs(1_797_516_720);
        autosave_copy(&project, &wedding, None, "Wedding", EARLIER);
        let first = free_aside_path(&wedding, now);
        assert_eq!(first, aside_path(&wedding, now));
        move_recovery(&wedding, &first).unwrap();
        autosave_copy(&project, &wedding, None, "Wedding", "third");
        assert!(move_recovery(&wedding, &first).is_err(), "taken");
        assert!(written_by(&first, EARLIER), "and not replaced");
        assert!(written_by(&wedding, "third"), "nothing moved");
        let second = free_aside_path(&wedding, now);
        assert_eq!(second, aside_path(&wedding, now + Duration::from_secs(1)));
        move_recovery(&wedding, &second).unwrap();
        assert!(written_by(&second, "third") && !wedding.exists());
        // A discarded copy keeps its aside name taken too.
        discard_recovery(&second).unwrap();
        assert_eq!(
            free_aside_path(&wedding, now),
            aside_path(&wedding, now + Duration::from_secs(2))
        );

        // The sidecar can't follow (its new name is taken): the copy moves back.
        let from = tmp.path().join("Film.framecut");
        let to = tmp.path().join("Film.recovered-1.framecut");
        autosave_copy(&project, &from, None, "Film", EARLIER);
        fs::write(sidecar_path(&to), "{}").unwrap();
        assert!(move_recovery(&from, &to).is_err());
        assert!(from.exists() && written_by(&from, EARLIER));
        assert!(!to.exists());
        assert_eq!(fs::read(sidecar_path(&to)).unwrap(), b"{}");
    }

    #[test]
    fn autosave_times_read_like_a_clock() {
        let tz = jiff::tz::TimeZone::fixed(jiff::tz::offset(1));
        // 17 Dec 2026, 15:00 in UTC+1.
        let now = UNIX_EPOCH + Duration::from_secs(1_797_516_000);
        let ago = |secs: u64| now - Duration::from_secs(secs);
        assert_eq!(autosaved_label(ago(28 * 60), now, &tz), "today 14:32");
        assert_eq!(
            autosaved_label(ago(16 * 3600 + 50 * 60), now, &tz),
            "yesterday 22:10"
        );
        assert_eq!(
            autosaved_label(ago(5 * 86400 + 6 * 3600), now, &tz),
            "12 Dec 09:00"
        );
    }
}
