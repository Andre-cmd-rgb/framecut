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

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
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
    saved: u64,
    autosaved: u64,
    /// The generation this project's own recovery copy holds: the copy this session's
    /// autosave wrote at [`ProjectFile::autosave_path`], or the one the project was restored
    /// from. `None` while it has none: a file under that name is then an earlier session's,
    /// and the user's to decide about.
    copy: Option<u64>,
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
            saved: 0,
            autosaved: 0,
            copy: None,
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

    /// Records a change to the project.
    pub fn changed(&mut self) {
        self.generation += 1;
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

    /// A recovery copy of `generation` was written at [`ProjectFile::autosave_path`]: the
    /// file there is this project's own from now on.
    pub fn autosaved(&mut self, generation: u64) {
        self.autosaved = self.autosaved.max(generation);
        self.copy = Some(generation);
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
        match self.copy {
            Some(held) if held <= self.saved => {
                self.copy = None;
                true
            }
            _ => false,
        }
    }

    /// "Don't Save": forgets the project's own recovery copy. True if it had one, for the
    /// caller to delete.
    pub fn take_copy(&mut self) -> bool {
        self.copy.take().is_some()
    }

    /// The project's recovery copy is no longer at its [`ProjectFile::autosave_path`] (the
    /// project was saved under another name while the copy held newer changes): those
    /// changes need a copy under the new name.
    fn disown_copy(&mut self) {
        self.copy = None;
        self.autosaved = self.saved;
    }

    /// Unsaved changes that no recovery copy holds yet.
    pub fn needs_autosave(&self) -> bool {
        self.is_dirty() && self.generation > self.autosaved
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
        dir.join(format!("{}-{id}.{EXTENSION}", self.name))
    }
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

/// Deletes a recovery copy and its sidecar (after a save, or "Don't Save").
pub fn remove_recovery(copy: &Path) {
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(sidecar_path(copy));
}

/// A save of `file` as it was at `generation` reached `path`, which now holds `on_disk` and
/// `saved` (the project had the identity `was` before; a Save As gives the copy a new one):
/// records it, and deletes the project's own recovery copy in `dir` once the saved file
/// holds everything in it ([`save_holds`], for `session`).
///
/// Only the copy this session wrote goes ([`ProjectFile::has_copy`]). A copy an earlier
/// session left under the same name, which the recovery bar offers, is not this project's
/// and stays until the user decides about it there. Saved under a new name while its copy
/// holds newer changes, the project leaves that copy under the old name (to be offered if
/// Framecut ends first) and needs a new one.
pub fn record_save(
    file: &mut ProjectFile,
    generation: u64,
    path: PathBuf,
    on_disk: DiskVersion,
    (saved, was): (Snapshot, ProjectId),
    dir: Option<&Path>,
    session: &str,
) {
    // Under the name and identity the project had until now.
    let own = dir.map(|d| file.autosave_path(d, was));
    file.saved(generation, path, on_disk, saved);
    if file.take_saved_copy() {
        if let Some(copy) = &own
            && read_sidecar(copy).is_some_and(|s| save_holds(&s, saved, was, session))
        {
            remove_recovery(copy);
        }
    } else if file.has_copy() && dir.map(|d| file.autosave_path(d, saved.id)) != own {
        file.disown_copy();
    }
}

/// Discard: renames the copy and its sidecar with a `.discarded` suffix, so
/// [`undo_discard`] can bring them back until the next launch deletes them.
pub fn discard_recovery(copy: &Path) -> std::io::Result<()> {
    fs::rename(copy, with_suffix(copy, DISCARDED))?;
    let sidecar = sidecar_path(copy);
    if sidecar.exists() {
        fs::rename(&sidecar, with_suffix(&sidecar, DISCARDED))?;
    }
    Ok(())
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

/// Moves a recovery copy and its sidecar, discarded or not, from `from` to `to`.
pub fn move_recovery(from: &Path, to: &Path) -> std::io::Result<()> {
    for (a, b) in [
        (from.to_path_buf(), to.to_path_buf()),
        (sidecar_path(from), sidecar_path(to)),
    ] {
        for (a, b) in [
            (a.clone(), b.clone()),
            (with_suffix(&a, DISCARDED), with_suffix(&b, DISCARDED)),
        ] {
            if a.exists() {
                fs::rename(&a, &b)?;
            }
        }
    }
    Ok(())
}

pub fn undo_discard(copy: &Path) -> std::io::Result<()> {
    fs::rename(with_suffix(copy, DISCARDED), copy)?;
    let sidecar = sidecar_path(copy);
    let gone = with_suffix(&sidecar, DISCARDED);
    if gone.exists() {
        fs::rename(&gone, &sidecar)?;
    }
    Ok(())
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

/// The recovery copies in `dir`, newest first, but those `session` (the running one) wrote.
/// Tidies the folder as it reads: copies the user discarded and sidecars without a copy are
/// deleted. No copy is: one older than its saved file is listed too
/// ([`Recovery::older_than_saved`]). Reads every copy to check it opens, so call it off the
/// UI thread.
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
            if !copy.exists() {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if path.extension().is_none_or(|e| e != EXTENSION) || !path.is_file() {
            continue;
        }
        out.extend(recovery_for(&path, true).filter(|r| r.session != session));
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
                Some(&autosave),
                NOW,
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
            Some(&autosave),
            NOW,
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
            Some(&autosave),
            NOW,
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
            Some(&autosave),
            NOW,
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
            Some(&autosave),
            NOW,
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
