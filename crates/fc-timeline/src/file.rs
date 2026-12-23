//! Reading project files: versioned JSON, read within limits so a damaged, hostile or wrong
//! file fails quickly with a clear error instead of exhausting memory or panicking later.
//! Saving is in `save.rs`.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use fc_core::TrackId;
use serde_json::Value;

use crate::identity::ProjectId;
use crate::model::{FormatVersion, Project};
use crate::save::DiskVersion;
use crate::transition::Transition;
use crate::{EditError, FileError, NotProject};

/// Project files end in `.framecut`; [`Project::save`] writes no other name.
pub const PROJECT_EXTENSION: &str = "framecut";

/// A transition that loading removed because it no longer fit its clips.
///
/// A Framecut that predates transitions (format 1.0) keeps them as unknown fields when it
/// edits a newer file, and saves them back unchanged after moving, trimming or deleting the
/// clips they join. Rather than refuse such a project, loading drops each transition whose
/// clips no longer meet or lack the handles or length it needs, and lists it here so the app
/// can tell the user. Saving the project leaves them out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedTransition {
    /// Index of the sequence it was in.
    pub sequence: usize,
    pub track: TrackId,
    /// The transition as saved.
    pub transition: Transition,
    /// Why it no longer fit: [`EditError::TransitionNotAdjacent`],
    /// [`EditError::NotEnoughHandles`] or [`EditError::TransitionDoesNotFit`].
    pub reason: EditError,
}

/// What loading accepts. The defaults are far beyond any real project and bound the memory
/// and time loading can take; tests and tools may lower them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadLimits {
    /// Largest file read: 64 MiB by default. A feature film's edit (20,000 clips with grades
    /// and catalog metadata for 2,000 files) is about 20 MB of the pretty-printed JSON
    /// Framecut writes, so this leaves three times that. With the limits below, the worst
    /// file allowed takes under 1 GB of memory while it opens.
    pub max_bytes: u64,
    /// Most JSON values (objects, arrays, strings, numbers, ...): 4 million by default, about
    /// twice the feature film above. Counted before parsing, so a file of millions of tiny
    /// values can't make a parse tree many times its size.
    pub max_values: u64,
    /// Most JSON objects: 500,000 by default, about three times the feature film above. Also
    /// counted before parsing, because the smallest object takes a hundred times its text in
    /// memory.
    pub max_objects: u64,
    /// Deepest nesting of objects and arrays: 64 by default. Framecut's own structure is about
    /// ten deep; the rest is for operation parameters and catalog metadata.
    pub max_depth: u32,
    /// Most media files: 100,000.
    pub max_media: u64,
    /// Most sequences: 1,000.
    pub max_sequences: u64,
    /// Most tracks in one sequence: 1,000.
    pub max_tracks: u64,
    /// Most clips and transitions in the whole project: 1,000,000.
    pub max_clips: u64,
    /// Most operations (grades, effects, levels) on one clip: 1,000.
    pub max_operations: u64,
}

impl LoadLimits {
    pub const DEFAULT: LoadLimits = LoadLimits {
        max_bytes: 64 << 20,
        max_values: 4_000_000,
        max_objects: 500_000,
        max_depth: 64,
        max_media: 100_000,
        max_sequences: 1_000,
        max_tracks: 1_000,
        max_clips: 1_000_000,
        max_operations: 1_000,
    };
}

impl Default for LoadLimits {
    fn default() -> Self {
        LoadLimits::DEFAULT
    }
}

/// A project read from a file, with what the file held ([`DiskVersion`]): pass it to the
/// next save of that file as [`crate::Expect::Unchanged`] to learn whether someone else
/// changed the file meanwhile.
#[derive(Debug)]
pub struct Loaded {
    pub project: Project,
    pub on_disk: DiskVersion,
}

impl Project {
    /// The project as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, FileError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Reads a project from JSON, within [`LoadLimits::DEFAULT`].
    ///
    /// Refuses text that is not a project, files beyond the limits, newer major versions and
    /// inconsistent timelines; keeps unknown operations and fields; makes sure new IDs never
    /// collide with saved ones. Transitions that no longer fit their clips are dropped and
    /// listed in [`Project::dropped_transitions`]. A file without an identity gets one derived
    /// from its contents ([`crate::ProjectId`]).
    pub fn from_json(json: &str) -> Result<Project, FileError> {
        Project::from_json_with(json, &LoadLimits::DEFAULT)
    }

    /// [`Project::from_json`] within `limits`.
    pub fn from_json_with(json: &str, limits: &LoadLimits) -> Result<Project, FileError> {
        let size = u64::try_from(json.len()).unwrap_or(u64::MAX);
        if size > limits.max_bytes {
            return Err(FileError::TooLarge {
                size,
                limit: limits.max_bytes,
            });
        }
        let text = scan(json.as_bytes(), limits)?;
        parse(text, limits)
    }

    /// Reads the project file at `path` within [`LoadLimits::DEFAULT`].
    pub fn load(path: impl AsRef<Path>) -> Result<Project, FileError> {
        Project::load_file(path, &LoadLimits::DEFAULT).map(|loaded| loaded.project)
    }

    /// Reads the project file at `path` within `limits`, and what the file held. A file that
    /// is not a project (a movie, a picture) fails after its first bytes, and one larger than
    /// [`LoadLimits::max_bytes`] before anything is read. Call it off the UI thread: a large
    /// project takes a moment to check.
    pub fn load_file(path: impl AsRef<Path>, limits: &LoadLimits) -> Result<Loaded, FileError> {
        let path = path.as_ref();
        let bytes = read_project_bytes(path, limits.max_bytes)?;
        let text = scan(&bytes, limits)?;
        let project = parse(text, limits)?;
        Ok(Loaded {
            project,
            on_disk: DiskVersion::of(&bytes),
        })
    }

    /// Transitions loading removed because they no longer fit their clips (see
    /// [`DroppedTransition`]). Empty for a project made in this session or loaded intact.
    /// The project then differs from its file, so the app should offer to save it.
    pub fn dropped_transitions(&self) -> &[DroppedTransition] {
        &self.dropped
    }

    /// Forgets the transitions loading removed: the project was saved, so its file no longer
    /// holds them.
    pub fn clear_dropped_transitions(&mut self) {
        self.dropped.clear();
    }
}

// What `TooComplex` errors count, where edits check it too.
pub(crate) const NESTING: &str = "levels of nesting";
pub(crate) const OPERATIONS: &str = "operations on a clip";

/// How much of a file is read first to tell a project from something else.
const HEAD: u64 = 4096;

/// Reads `path` whole, if it starts like a project and is at most `limit` bytes.
fn read_project_bytes(path: &Path, limit: u64) -> Result<Vec<u8>, FileError> {
    let io = crate::save::io;
    let meta = std::fs::metadata(path).map_err(io("read", path))?;
    if meta.is_dir() {
        return Err(FileError::NotAProject(NotProject::Folder));
    }
    if meta.len() > limit {
        return Err(FileError::TooLarge {
            size: meta.len(),
            limit,
        });
    }
    let mut file = File::open(path).map_err(io("read", path))?;
    let capacity = usize::try_from(meta.len().min(limit).saturating_add(1)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    (&mut file)
        .take(HEAD)
        .read_to_end(&mut bytes)
        .map_err(io("read", path))?;
    let complete = u64::try_from(bytes.len()).unwrap_or(u64::MAX) < HEAD;
    if let Err(reason) = starts_like_project(&bytes, complete) {
        return Err(FileError::NotAProject(reason));
    }
    // One byte past the limit tells a file that grew meanwhile from one that fits.
    let rest = limit.saturating_add(1).saturating_sub(HEAD);
    file.take(rest)
        .read_to_end(&mut bytes)
        .map_err(io("read", path))?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > limit {
        return Err(FileError::TooLarge { size, limit });
    }
    Ok(bytes)
}

/// The text after a UTF-8 byte order mark, if there is one. Framecut writes none, but an
/// editor may add one.
pub(crate) fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Whether `head`, the start of a file (all of it if `complete`), can start a project: JSON
/// text whose first value is an object. Otherwise says what the file seems to hold.
pub(crate) fn starts_like_project(head: &[u8], complete: bool) -> Result<(), NotProject> {
    // UTF-16 text (Notepad's "Unicode"), even a project saved that way: text Framecut can't
    // read, not binary data.
    if head.starts_with(b"\xFF\xFE") || head.starts_with(b"\xFE\xFF") {
        return Err(NotProject::Text);
    }
    let head = without_bom(head);
    match head.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => Ok(()),
        None if complete => Err(NotProject::Empty),
        // Only spaces so far: the rest decides.
        None => Ok(()),
        Some(_) if looks_binary(head) => Err(NotProject::Binary),
        Some(_) => Err(NotProject::Text),
    }
}

/// Control characters other than line breaks and tabs, or bytes that are not UTF-8 (allowing
/// a character cut off at the end).
fn looks_binary(bytes: &[u8]) -> bool {
    let control = |b: &u8| b.is_ascii_control() && !matches!(b, b'\t' | b'\n' | b'\r' | 0x0C);
    if bytes.iter().any(control) {
        return true;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => false,
        Err(e) => e.error_len().is_some(),
    }
}

/// Checks a whole file before parsing it: UTF-8 text starting with an object, no deeper than
/// `limits.max_depth` and with at most `limits.max_values` values, `limits.max_objects` of
/// them objects. Returns the text without a byte order mark.
pub(crate) fn scan<'a>(bytes: &'a [u8], limits: &LoadLimits) -> Result<&'a str, FileError> {
    starts_like_project(bytes, true).map_err(FileError::NotAProject)?;
    let bytes = without_bom(bytes);
    let text =
        std::str::from_utf8(bytes).map_err(|_| FileError::NotAProject(NotProject::Binary))?;
    // Each value adds at most one opening bracket, comma or colon, plus the first.
    let (mut values, mut objects, mut depth) = (1_u64, 0_u64, 0_u32);
    let (mut in_string, mut escaped) = (false, false);
    for &b in bytes {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > limits.max_depth {
                    return Err(FileError::TooComplex {
                        what: NESTING,
                        limit: limits.max_depth.into(),
                    });
                }
                values += 1;
                objects += u64::from(b == b'{');
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' | b':' => values += 1,
            _ => continue,
        }
        if values > limits.max_values {
            return Err(FileError::TooComplex {
                what: "saved values",
                limit: limits.max_values,
            });
        }
        if objects > limits.max_objects {
            return Err(FileError::TooComplex {
                what: "saved items",
                limit: limits.max_objects,
            });
        }
    }
    Ok(text)
}

/// Parses checked text: version first (a newer major version may change anything), then the
/// counts in [`LoadLimits`], then the typed project and its invariants.
fn parse(text: &str, limits: &LoadLimits) -> Result<Project, FileError> {
    let value: Value = serde_json::from_str(text)?;
    let version: FormatVersion = value
        .get("format_version")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .ok_or(FileError::MissingVersion)?;
    if version.major > FormatVersion::CURRENT.major {
        return Err(FileError::NewerVersion {
            found: version,
            supported: FormatVersion::CURRENT,
        });
    }
    if version.major < FormatVersion::CURRENT.major {
        // Version 1 is the first format. Migrations from older majors would go here.
        return Err(FileError::UnsupportedVersion(version));
    }
    check_counts(&value, limits)?;
    let mut project: Project = serde_json::from_value(value)?;
    project.format_version = version.max(FormatVersion::CURRENT);
    if project.id.is_nil() {
        project.id = ProjectId::derived(text.as_bytes());
    }
    project.validate_loaded().map_err(FileError::Invalid)?;
    Ok(project)
}

/// Media, sequences, tracks, clips and operations within `limits`. Wrong shapes are left for
/// typed parsing to report.
fn check_counts(project: &Value, limits: &LoadLimits) -> Result<(), FileError> {
    fn items<'v>(value: &'v Value, key: &str) -> &'v [Value] {
        value
            .get(key)
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
    }
    fn at_most(what: &'static str, count: usize, limit: u64) -> Result<(), FileError> {
        if u64::try_from(count).unwrap_or(u64::MAX) > limit {
            return Err(FileError::TooComplex { what, limit });
        }
        Ok(())
    }
    at_most(
        "media files",
        items(project, "media").len(),
        limits.max_media,
    )?;
    let sequences = items(project, "sequences");
    at_most("sequences", sequences.len(), limits.max_sequences)?;
    let mut clips = 0_usize;
    for seq in sequences {
        let tracks = items(seq, "tracks");
        at_most("tracks in a sequence", tracks.len(), limits.max_tracks)?;
        for track in tracks {
            let on_track = items(track, "clips");
            clips = clips
                .saturating_add(on_track.len())
                .saturating_add(items(track, "transitions").len());
            at_most("clips and transitions", clips, limits.max_clips)?;
            for clip in on_track {
                let operations = items(clip, "operations").len();
                at_most(OPERATIONS, operations, limits.max_operations)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_tell_projects_from_other_files() {
        assert_eq!(starts_like_project(b"{\"format_version\"", false), Ok(()));
        assert_eq!(starts_like_project(b"\xEF\xBB\xBF \r\n\t{", true), Ok(()));
        assert_eq!(starts_like_project(b"   ", false), Ok(()));
        assert_eq!(starts_like_project(b"  \n", true), Err(NotProject::Empty));
        assert_eq!(starts_like_project(b"", true), Err(NotProject::Empty));
        // An MP4 or MOV starts with a box size and `ftyp`.
        let movie = b"\0\0\0\x20ftypqt  \0\0\x02\0qt  \0\0\0\0\0\0\0\x08wide";
        assert_eq!(starts_like_project(movie, false), Err(NotProject::Binary));
        assert_eq!(
            starts_like_project(b"\x89PNG\r\n\x1a\n", false),
            Err(NotProject::Binary)
        );
        assert_eq!(
            starts_like_project(b"\xFF\xD8\xFF\xE0", false),
            Err(NotProject::Binary)
        );
        let lut = b"TITLE \"Film\"\nLUT_3D_SIZE 33\n0.0 0.0 0.0\n";
        assert_eq!(starts_like_project(lut, true), Err(NotProject::Text));
        assert_eq!(starts_like_project(b"[1, 2]", true), Err(NotProject::Text));
        // UTF-16 text, little and big endian, is text, not binary data.
        let utf16 = b"\xFF\xFE{\0\"\0f\0";
        assert_eq!(starts_like_project(utf16, false), Err(NotProject::Text));
        assert_eq!(
            starts_like_project(b"\xFE\xFF\0{\0\"", false),
            Err(NotProject::Text)
        );
        // A multi-byte character cut off at the end of the head is still text.
        assert_eq!(
            starts_like_project(&"caf\u{e9}".as_bytes()[..4], false),
            Err(NotProject::Text)
        );
    }

    #[test]
    fn scanning_counts_values_and_depth_outside_strings() {
        let limits = LoadLimits {
            max_values: 7,
            max_depth: 2,
            ..LoadLimits::DEFAULT
        };
        assert!(scan(br#"{"a": [1, 2], "b": "x,y:[{"}"#, &limits).is_ok());
        assert!(matches!(
            scan(br#"{"a": [1, 2, 3, 4, 5]}"#, &limits),
            Err(FileError::TooComplex {
                what: "saved values",
                ..
            })
        ));
        assert!(matches!(
            scan(br#"{"a": [[1]]}"#, &limits),
            Err(FileError::TooComplex {
                what: "levels of nesting",
                ..
            })
        ));
        // Escaped quotes don't end a string.
        assert!(scan(br#"{"a": "\"[[[[,,,,"}"#, &limits).is_ok());
        assert!(matches!(
            scan(b"{\"a\": \"\xFF\"}", &limits),
            Err(FileError::NotAProject(NotProject::Binary))
        ));
    }
}
