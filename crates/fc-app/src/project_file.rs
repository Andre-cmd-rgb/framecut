//! The open project's file: where it is saved, whether it has unsaved changes, what the window
//! title says and where autosave writes.
//!
//! Every change to the project bumps a generation number; the file is clean when the saved
//! generation is the current one. Saving writes a copy of the project on a background thread
//! with `fc-timeline`'s atomic save, so the UI never waits for the disk. Autosave runs a few
//! minutes after the first unsaved change and only then: no timer exists while the project is
//! clean or already autosaved. It writes a recovery copy in the app's data folder and never
//! overwrites the user's file behind their back.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Project files end in `.framecut`.
pub const EXTENSION: &str = "framecut";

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
        }
    }

    /// Different for every project opened or created in this run.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// A project just read from `path`.
    pub fn opened(path: PathBuf) -> ProjectFile {
        ProjectFile {
            name: name_of(&path),
            path: Some(path),
            ..ProjectFile::new("")
        }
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

    /// The project as it was at `generation` is now in `path`. Changes made while it was being
    /// written keep the project dirty.
    pub fn saved(&mut self, generation: u64, path: PathBuf) {
        self.saved = generation;
        self.autosaved = self.autosaved.max(generation);
        self.name = name_of(&path);
        self.path = Some(path);
    }

    /// A recovery copy of `generation` was written.
    pub fn autosaved(&mut self, generation: u64) {
        self.autosaved = self.autosaved.max(generation);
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

/// `path` with the `.framecut` extension if it has none (save dialogs may drop it).
pub fn with_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_some() {
        path
    } else {
        path.with_extension(EXTENSION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;
    use fc_core::{FrameRate, Time};
    use fc_playback::grade::GradeParams;
    use fc_timeline::{Edit, NewClip, Project, TrackKind};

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
        f.saved(started, PathBuf::from("C:/films/Trip.framecut"));
        assert_eq!(f.name(), "Trip");
        assert!(f.is_dirty());
        f.saved(f.generation(), PathBuf::from("C:/films/Trip.framecut"));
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
        assert_eq!(
            with_extension(PathBuf::from("a/b")),
            PathBuf::from("a/b.framecut")
        );
        assert_eq!(
            with_extension(PathBuf::from("a/b.json")),
            PathBuf::from("a/b.json")
        );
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
        file.saved(file.generation(), path.clone());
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
}
