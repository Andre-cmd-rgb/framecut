//! The open project's file: where it is saved, whether it has unsaved changes, what the window
//! title says and where autosave writes.
//!
//! Every change to the project bumps a generation number; the file is clean when the saved
//! generation is the current one. Saving writes a copy of the project on a background thread
//! with `fc-timeline`'s atomic save, so the UI never waits for the disk. Autosave runs a few
//! minutes after the first unsaved change and only then: no timer exists while the project is
//! clean or already autosaved. It writes a recovery copy in the app's data folder and never
//! overwrites the user's file behind their back.
//!
//! Each recovery copy has a sidecar, `{copy}.json`, naming the file it belongs to, so the next
//! launch can offer it back ([`list_recoveries`]). A save deletes the copy, and so does
//! choosing "Don't Save": a copy that exists at startup means Framecut ended without the user
//! deciding.
//!
//! Only the user's decision deletes a copy. A project deletes the copy it wrote itself in this
//! session ([`ProjectFile::has_copy`]), never one that an earlier session left under the same
//! name, and the listing deletes none for being older than its saved file: a file's time says
//! when it was written, not what is in it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fc_timeline::{DiskVersion, Project};
use serde::{Deserialize, Serialize};

/// Project files end in `.framecut`.
pub const EXTENSION: &str = fc_timeline::PROJECT_EXTENSION;

/// Delay from the first unsaved change to the autosave.
pub const AUTOSAVE_DELAY: Duration = Duration::from_secs(180);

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
    /// then it is called `name`) and has unsaved changes. The user's file is untouched until
    /// they save.
    ///
    /// The copy is not the project's own yet. Once it is at the project's
    /// [`ProjectFile::autosave_path`], [`ProjectFile::autosaved`] makes it so: it already holds
    /// the changes, and a save or "Don't Save" deletes it. A copy that can't be put there
    /// stays where it is, still offered, and the project autosaves like any other.
    pub fn restored(original: Option<PathBuf>, name: &str) -> ProjectFile {
        let mut file = match original {
            Some(path) => ProjectFile::opened(path),
            None => ProjectFile::new(name),
        };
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

    /// The project as it was at `generation` is now in `path`, which holds `on_disk`. Changes
    /// made while it was being written keep the project dirty.
    pub fn saved(&mut self, generation: u64, path: PathBuf, on_disk: DiskVersion) {
        self.saved = generation;
        self.autosaved = self.autosaved.max(generation);
        self.name = name_of(&path);
        self.path = Some(path);
        self.on_disk = Some(on_disk);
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

    /// The recovery copy in `dir`: named after the project and, for saved projects, a hash of
    /// its path, so two projects with the same name never share one. The hash is stable
    /// across builds, so a project keeps its recovery file after an update.
    pub fn autosave_path(&self, dir: &Path) -> PathBuf {
        let stem = match &self.path {
            Some(p) => format!("{}-{:08x}", self.name, stable_hash(&p.to_string_lossy())),
            None => self.name.clone(),
        };
        dir.join(format!("{stem}.{EXTENSION}"))
    }
}

/// 64-bit FNV-1a, truncated. Unlike `DefaultHasher`, its value never changes between Rust
/// versions or platforms.
fn stable_hash(text: &str) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as u32
}

/// `<local data dir>/Framecut/Autosave`.
pub fn autosave_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Framecut").join("Autosave"))
}

/// The project name for a file: its name without the extension.
pub fn name_of(path: &Path) -> String {
    path.file_stem().map_or_else(
        || "Untitled".to_string(),
        |s| s.to_string_lossy().into_owned(),
    )
}

/// What a recovery copy's sidecar says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Sidecar {
    /// The project file the copy belongs to; `None` if it was never saved.
    original: Option<PathBuf>,
    name: String,
    autosaved_unix: u64,
}

/// Suffix of copies the user discarded, deleted at the next launch.
pub const DISCARDED: &str = "discarded";

/// `{copy}.json`: `Trip-1a2b3c4d.framecut.json`.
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

/// Autosave: writes `project` to the recovery copy `copy` (atomically, creating the folder),
/// then its sidecar naming `original` (`None` for a never-saved project called `name`).
pub fn write_recovery(
    project: &Project,
    copy: &Path,
    original: Option<&Path>,
    name: &str,
) -> Result<(), String> {
    if let Some(dir) = copy.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    project.save(copy).map_err(|e| e.to_string())?;
    // Saving keeps the previous copy as a backup; a recovery copy doesn't need one.
    let _ = fs::remove_file(Project::backup_path(copy));
    let sidecar = Sidecar {
        original: original.map(Path::to_path_buf),
        name: name.to_string(),
        autosaved_unix: unix_seconds(SystemTime::now()),
    };
    let json = serde_json::to_vec_pretty(&sidecar).map_err(|e| e.to_string())?;
    write_atomic(&sidecar_path(copy), &json).map_err(|e| e.to_string())
}

/// Deletes a recovery copy and its sidecar (after a save, or "Don't Save").
pub fn remove_recovery(copy: &Path) {
    let _ = fs::remove_file(copy);
    let _ = fs::remove_file(sidecar_path(copy));
}

/// A save of `file` as it was at `generation` reached `path`, which now holds `on_disk`:
/// records it, and deletes the project's own recovery copy in `dir` once the saved file
/// holds everything in it.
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
    dir: Option<&Path>,
) {
    // Under the name the project had until now.
    let own = dir.map(|d| file.autosave_path(d));
    file.saved(generation, path, on_disk);
    if file.take_saved_copy() {
        if let Some(copy) = &own {
            remove_recovery(copy);
        }
    } else if file.has_copy() && dir.map(|d| file.autosave_path(d)) != own {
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
/// `Trip-1a2b3c4d.recovered-1797516720.framecut`, next to it.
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
}

impl Recovery {
    /// The file the copy belongs to was written after the copy. The copy may still hold
    /// changes the file doesn't (another program or session wrote the file, a sync or a
    /// checkout gave it a new time), so it is offered like any other, and says so.
    pub fn older_than_saved(&self) -> bool {
        self.saved.is_some_and(|saved| saved >= self.autosaved)
    }
}

/// `Trip-1a2b3c4d` (a copy of a saved project, named by its path's hash) is `Trip`.
fn name_without_hash(stem: &str) -> String {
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

/// The recovery copies in `dir`, newest first. Tidies the folder as it reads: copies the user
/// discarded and sidecars without a copy are deleted. No copy is: one older than its saved
/// file is listed too ([`Recovery::older_than_saved`]). Reads every copy to check it opens,
/// so call it off the UI thread.
pub fn list_recoveries(dir: &Path) -> Vec<Recovery> {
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
        out.extend(recovery_for(&path, true));
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.autosaved));
    out
}

/// The recovery copy at `copy`, if there is one. Nothing is deleted: whether the copy is
/// worth keeping is the user's call. With `check`, the copy is read to see that it opens.
pub fn recovery_for(copy: &Path, check: bool) -> Option<Recovery> {
    let modified = fs::metadata(copy).and_then(|m| m.modified()).ok()?;
    let sidecar: Option<Sidecar> = fs::read(sidecar_path(copy))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let original = sidecar.as_ref().and_then(|s| s.original.clone());
    let saved = original
        .as_deref()
        .and_then(|o| fs::metadata(o).and_then(|m| m.modified()).ok());
    let name = sidecar.map_or_else(|| name_without_hash(&name_of(copy)), |s| s.name);
    let problem = check
        .then(|| Project::load(copy).err().map(|e| e.to_string()))
        .flatten();
    Some(Recovery {
        copy: copy.to_path_buf(),
        original,
        name,
        autosaved: modified,
        saved,
        problem,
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

    #[test]
    fn dirty_tracking_title_and_autosave_policy() {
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
        f.saved(started, PathBuf::from("C:/films/Trip.framecut"), v());
        assert_eq!(f.name(), "Trip");
        assert!(f.is_dirty());
        f.saved(f.generation(), PathBuf::from("C:/films/Trip.framecut"), v());
        assert!(!f.is_dirty());
        assert!(!f.needs_autosave());
        assert_eq!(f.window_title(), "Trip \u{2014} Framecut");
        assert_eq!(f.suggested_file_name(), "Trip.framecut");

        let dir = Path::new("C:/data");
        let a = f.autosave_path(dir);
        let other = ProjectFile::opened(PathBuf::from("D:/elsewhere/Trip.framecut"));
        assert_ne!(a, other.autosave_path(dir));
        assert!(a.starts_with(dir));
        assert_eq!(
            ProjectFile::new("Untitled").autosave_path(dir),
            dir.join("Untitled.framecut")
        );
        // Recovery names must not change between builds: FNV-1a's published test vector.
        assert_eq!(stable_hash("a"), 0x8601_ec8c);
        assert_eq!(
            ProjectFile::opened(PathBuf::from("C:/films/Trip.framecut")).autosave_path(dir),
            a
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
    }

    /// Save and open through `fc-timeline`'s atomic save: edits, grades and media survive.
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
        file.saved(file.generation(), path.clone(), v());
        assert!(!file.is_dirty());

        let opened = Project::load(&path).unwrap();
        let reopened = ProjectFile::opened(path.clone());
        assert_eq!(reopened.name(), "Trip");
        assert!(!reopened.is_dirty());
        assert_eq!(opened.to_json().unwrap(), project.to_json().unwrap());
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
    /// reason, and quietly deletes stale, discarded and orphaned files.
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
        project.save(&trip).unwrap();
        set_modified(&trip, now - 2 * hour);
        let trip_file = ProjectFile::opened(trip.clone());
        let trip_copy = trip_file.autosave_path(&autosave);
        write_recovery(&project, &trip_copy, Some(&trip), "Trip").unwrap();
        set_modified(&trip_copy, now - hour);
        assert!(sidecar_path(&trip_copy).exists());
        assert!(!Project::backup_path(&trip_copy).exists());

        // Wedding: its file was written after its copy. The copy may still hold changes the
        // file doesn't (who wrote the file is unknown), so it is kept and says it is older.
        let wedding = films.join("Wedding.framecut");
        project.save(&wedding).unwrap();
        let wedding_copy = ProjectFile::opened(wedding.clone()).autosave_path(&autosave);
        write_recovery(&project, &wedding_copy, Some(&wedding), "Wedding").unwrap();
        set_modified(&wedding_copy, now - 3 * hour);
        set_modified(&wedding, now - hour);

        // Never saved, autosaved half an hour ago.
        let untitled = ProjectFile::new("Untitled").autosave_path(&autosave);
        write_recovery(&project, &untitled, None, "Untitled").unwrap();
        set_modified(&untitled, now - hour / 2);

        // A copy that doesn't open, from an older build without a sidecar.
        let broken = autosave.join("Broken-0badf00d.framecut");
        fs::write(&broken, "{ not a project").unwrap();
        set_modified(&broken, now - 4 * hour);

        // Leftovers: a discarded copy and a sidecar whose copy is gone.
        let gone = autosave.join("Old.framecut.discarded");
        fs::write(&gone, "x").unwrap();
        let orphan = autosave.join("Lost.framecut.json");
        fs::write(&orphan, "{}").unwrap();

        let list = list_recoveries(&autosave);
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
        assert_eq!(list[0].original, None);
        assert_eq!(list[0].saved, None);
        assert!(
            !list[0].older_than_saved(),
            "never saved: nothing to be older than"
        );
        assert!(list[3].problem.is_some(), "the broken copy says why");
        assert_eq!(list[3].original, None);

        // No copy is deleted for its age: only the user decides.
        assert_eq!(list[2].copy, wedding_copy);
        assert!(list[2].older_than_saved());
        assert!(wedding_copy.exists() && sidecar_path(&wedding_copy).exists());
        assert!(wedding.exists(), "the user's file is never touched");
        assert!(!gone.exists() && !orphan.exists());
        assert!(list_recoveries(&dir.path().join("missing")).is_empty());
        // Opening the project asks about its copy the same way, and deletes nothing either.
        let again = recovery_for(&wedding_copy, false).expect("still there");
        assert!(again.older_than_saved() && again.problem.is_none());
        assert!(wedding_copy.exists());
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
        let project = crate::demo::demo().project;
        let trip = films.join("Trip.framecut");
        let listed = |autosave: &Path| -> Vec<String> {
            list_recoveries(autosave)
                .into_iter()
                .map(|r| r.name)
                .collect()
        };
        // A save of the project as it is now, as the workspace records one.
        let save_now = |file: &mut ProjectFile, to: &Path| {
            let generation = file.generation();
            record_save(file, generation, to.to_path_buf(), v(), Some(&autosave));
        };

        // An untitled project's session ended without a decision. The next session's
        // untitled project is saved before its first autosave: the copy is not its own.
        let crashed = ProjectFile::new("Untitled").autosave_path(&autosave);
        write_recovery(&project, &crashed, None, "Untitled").unwrap();
        let mut file = ProjectFile::new("Untitled");
        assert_eq!(file.autosave_path(&autosave), crashed, "the same name");
        file.changed();
        assert!(!file.has_copy());
        project.save(&trip).unwrap();
        save_now(&mut file, &trip);
        assert!(!file.is_dirty());
        assert!(crashed.exists() && sidecar_path(&crashed).exists());
        assert_eq!(listed(&autosave), ["Untitled"]);
        // "Don't Save" has nothing of this project's to delete either.
        assert!(!file.take_copy());

        // The same for a file with a copy from an earlier session: saving the open project
        // leaves it, and the next launch still lists it, as older than the file.
        let own = file.autosave_path(&autosave);
        assert_eq!(
            own,
            ProjectFile::opened(trip.clone()).autosave_path(&autosave)
        );
        write_recovery(&project, &own, Some(&trip), "Trip").unwrap();
        set_modified(&own, SystemTime::now() - Duration::from_secs(3600));
        file.changed();
        project.save(&trip).unwrap();
        save_now(&mut file, &trip);
        assert!(own.exists() && sidecar_path(&own).exists());
        let list = list_recoveries(&autosave);
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|r| r.copy == own && r.older_than_saved()));

        // Autosave moves that copy aside and writes the project's own, which the save that
        // holds it deletes, also while newer changes are waiting.
        let aside = aside_path(&own, UNIX_EPOCH + Duration::from_secs(1_797_516_720));
        move_recovery(&own, &aside).unwrap();
        file.changed();
        write_recovery(&project, &own, Some(&trip), "Trip").unwrap();
        file.autosaved(file.generation());
        assert!(file.has_copy() && !file.needs_autosave());
        let held = file.generation();
        file.changed();
        record_save(&mut file, held, trip.clone(), v(), Some(&autosave));
        assert!(!own.exists() && !sidecar_path(&own).exists());
        assert!(!file.has_copy());
        assert!(file.is_dirty() && file.needs_autosave());
        assert!(
            aside.exists(),
            "the earlier session's copy is still the user's"
        );

        // A copy newer than the save (autosaved while the save was written) stays until a
        // save holds it.
        write_recovery(&project, &own, Some(&trip), "Trip").unwrap();
        file.autosaved(file.generation());
        record_save(&mut file, held, trip.clone(), v(), Some(&autosave));
        assert!(own.exists() && file.has_copy());
        save_now(&mut file, &trip);
        assert!(!own.exists() && !file.has_copy() && !file.is_dirty());

        // Saved under a new name while its copy holds newer changes: the copy stays under
        // the old name, no longer the project's, and the changes get a new one.
        file.changed();
        write_recovery(&project, &own, Some(&trip), "Trip").unwrap();
        file.autosaved(file.generation());
        let cut = films.join("Cut.framecut");
        let before = file.generation() - 1;
        record_save(&mut file, before, cut.clone(), v(), Some(&autosave));
        assert!(own.exists(), "it holds changes no file has");
        assert!(!file.has_copy() && file.needs_autosave());
        assert_ne!(file.autosave_path(&autosave), own);
        // "Don't Save" deletes the project's own copy and nothing else.
        write_recovery(&project, &file.autosave_path(&autosave), Some(&cut), "Cut").unwrap();
        file.autosaved(file.generation());
        assert!(file.take_copy());
        assert!(!file.take_copy());
    }

    /// Restore opens the copy as the original file with unsaved changes; discard renames the
    /// copy so undo can bring it back, and the next launch deletes it.
    #[test]
    fn restore_points_at_the_original_and_discard_can_be_undone() {
        let original = PathBuf::from("D:/Films/Trip.framecut");
        let mut f = ProjectFile::restored(Some(original.clone()), "Trip");
        assert_eq!(f.path(), Some(original.as_path()));
        assert!(f.is_dirty());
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
        assert_eq!(
            f.autosave_path(dir),
            ProjectFile::opened(original).autosave_path(dir),
            "later autosaves update the same copy, and a save deletes it"
        );
        let never = ProjectFile::restored(None, "Untitled 2");
        assert_eq!(never.path(), None);
        assert_eq!(never.name(), "Untitled 2");
        assert!(never.is_dirty());

        let tmp = TempDir::new("discard");
        let project = crate::demo::demo().project;
        let copy = tmp.path().join("Trip-1a2b3c4d.framecut");
        write_recovery(&project, &copy, None, "Trip").unwrap();
        discard_recovery(&copy).unwrap();
        assert!(!copy.exists() && !sidecar_path(&copy).exists());
        assert!(list_recoveries(tmp.path()).is_empty() || !copy.exists());
        // The listing above purged the discarded files; discard again and undo instead.
        write_recovery(&project, &copy, None, "Trip").unwrap();
        discard_recovery(&copy).unwrap();
        undo_discard(&copy).unwrap();
        assert!(copy.exists() && sidecar_path(&copy).exists());
        let list = list_recoveries(tmp.path());
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Trip");
        remove_recovery(&copy);
        assert!(list_recoveries(tmp.path()).is_empty());
        assert_eq!(name_without_hash("Trip-1a2b3c4d"), "Trip");
        assert_eq!(name_without_hash("Trip-2026"), "Trip-2026");
    }

    /// A copy the bar offers moves aside before autosave writes its name again, and is still
    /// listed there, with its sidecar, as the same project.
    #[test]
    fn offered_copies_move_aside_for_autosave() {
        let tmp = TempDir::new("aside");
        let project = crate::demo::demo().project;
        let copy = tmp.path().join("Untitled.framecut");
        write_recovery(&project, &copy, None, "Untitled").unwrap();
        let aside = aside_path(&copy, UNIX_EPOCH + Duration::from_secs(1_797_516_720));
        assert_eq!(
            aside.file_name().unwrap().to_string_lossy(),
            "Untitled.recovered-1797516720.framecut"
        );
        move_recovery(&copy, &aside).unwrap();
        assert!(!copy.exists() && !sidecar_path(&copy).exists());
        assert!(aside.exists() && sidecar_path(&aside).exists());
        // The new session's autosave takes the name; both are offered at the next launch.
        write_recovery(&project, &copy, None, "Untitled").unwrap();
        let list = list_recoveries(tmp.path());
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
