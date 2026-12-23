//! Small per-user settings: panel sizes, which panels are open, whether waveforms are shown,
//! where the last export went, whether crash dumps are written, and the projects opened lately.
//!
//! Stored as JSON in the user's config directory (`<config>/Framecut/settings.json`). A field
//! that is missing or can't be read has its default, and the others keep what they say.
//! Written only when the user changes one (end of a divider drag, a panel toggle, an export, a
//! project opened or saved), never on a timer.
//!
//! Older and newer builds and several running Framecuts share the file: a save reads it again
//! and changes only what the user changed in this Framecut since it started. The rest stays as
//! it is there, also fields this build doesn't know or can't read.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::delivery::ExportChoices;
use crate::start::merged_recent;

/// Panel sizes in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub media_width: f32,
    pub inspector_width: f32,
    pub timeline_height: f32,
    /// The timeline's track headers: ID, name and buttons.
    pub track_header_width: f32,
    pub media_open: bool,
    pub inspector_open: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            media_width: 260.0,
            inspector_width: 290.0,
            timeline_height: 300.0,
            track_header_width: 164.0,
            media_open: true,
            inspector_open: true,
        }
    }
}

pub const MIN_SIDE_PANEL: f32 = 180.0;
/// The inspector holds the grade sliders, which need room for a label, a track and a value.
pub const MIN_INSPECTOR: f32 = 240.0;
pub const MIN_TIMELINE: f32 = 140.0;
/// Room for an audio track's ID and its three buttons, and for a long name beside them.
pub const TRACK_HEADER: std::ops::RangeInclusive<f32> = 116.0..=260.0;
/// The viewer keeps at least this much of the window.
pub const MIN_VIEWER_WIDTH: f32 = 320.0;
pub const MIN_VIEWER_HEIGHT: f32 = 180.0;

impl Layout {
    /// Keeps panels inside a window of `width` x `height` (the area below the top bar and
    /// above the status bar), leaving room for the viewer.
    pub fn clamped(mut self, width: f32, height: f32) -> Layout {
        let sanitize = |v: f32, default: f32| if v.is_finite() { v } else { default };
        let d = Layout::default();
        self.media_width = sanitize(self.media_width, d.media_width);
        self.inspector_width = sanitize(self.inspector_width, d.inspector_width);
        self.timeline_height = sanitize(self.timeline_height, d.timeline_height);
        // Whole pixels keep the line next to the headers crisp.
        self.track_header_width = sanitize(self.track_header_width, d.track_header_width)
            .round()
            .clamp(*TRACK_HEADER.start(), *TRACK_HEADER.end());

        let side_room = (width - MIN_VIEWER_WIDTH).max(2.0 * MIN_SIDE_PANEL);
        self.media_width = self.media_width.clamp(MIN_SIDE_PANEL, side_room / 2.0);
        self.inspector_width = self
            .inspector_width
            .clamp(MIN_INSPECTOR, (side_room / 2.0).max(MIN_INSPECTOR));
        let max_timeline = (height - MIN_VIEWER_HEIGHT).max(MIN_TIMELINE);
        self.timeline_height = self.timeline_height.clamp(MIN_TIMELINE, max_timeline);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub layout: Layout,
    /// Have the operating system write a crash dump when Framecut crashes (off by default:
    /// dumps hold parts of memory, which may include names of the user's files).
    pub crash_dumps: bool,
    /// Projects opened or saved lately, latest first.
    pub recent: Vec<PathBuf>,
    /// The timeline shows the waveforms of its audio clips.
    pub waveforms: bool,
    /// The viewer shows safe-area guides around the selected title.
    pub safe_guides: bool,
    pub export: ExportChoices,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            layout: Layout::default(),
            crash_dumps: false,
            recent: Vec::new(),
            waveforms: true,
            safe_guides: true,
            export: ExportChoices::default(),
        }
    }
}

impl Settings {
    /// `<config dir>/Framecut/settings.json`, or `None` if the platform has no config dir.
    pub fn default_path() -> Option<PathBuf> {
        crate::paths::config_dir().map(|d| d.join("settings.json"))
    }

    /// Reads settings. What the file doesn't have (all of it on first launch) or can't be read
    /// has its default; the log says what can't.
    pub fn load(path: &Path) -> Settings {
        let shown = path.display();
        match Found::read(path) {
            Ok(Found::Nothing) => Settings::default(),
            Ok(Found::Fields(fields)) => {
                let (settings, unread) = Settings::from_fields(&fields);
                for field in unread {
                    log::warn!("can't read all of `{field}` in {shown}: using its default");
                }
                settings
            }
            Ok(Found::Other(_)) => {
                log::warn!("{shown} holds no settings: using the defaults");
                Settings::default()
            }
            Err(e) => {
                log::warn!("can't read the settings in {shown}, using the defaults: {e}");
                Settings::default()
            }
        }
    }

    /// The names of the user's projects and films in here: what a diagnostic report must not say.
    pub fn names(&self) -> impl Iterator<Item = String> + '_ {
        let projects = self.recent.iter().filter_map(|p| p.file_stem());
        projects
            .map(|n| n.to_string_lossy().into_owned())
            .chain(self.export.name.iter().map(|(_, name)| name.clone()))
    }

    /// The settings in `fields`, and the names of those that can't be read.
    fn from_fields(fields: &Map<String, Value>) -> (Settings, Vec<String>) {
        let defaults = Settings::default().fields().unwrap_or_default();
        let reads = |v: &Value| Settings::deserialize(v).is_ok();
        let (defaults, found) = (Value::Object(defaults), Value::Object(fields.clone()));
        let mut unread = Vec::new();
        let readable = readable(&defaults, &found, "", &reads, &mut unread);
        (Settings::deserialize(readable).unwrap_or_default(), unread)
    }

    fn fields(&self) -> serde_json::Result<Map<String, Value>> {
        serde_json::from_value(serde_json::to_value(self)?)
    }

    /// Writes what changed since `before`, the settings as this Framecut last read or wrote
    /// them, over what the file holds now. A file that holds no settings at all is replaced,
    /// and kept beside it as `settings.json.bad`; one that can't be read is left alone.
    ///
    /// Atomic: a temporary file next to the target, then a rename.
    pub fn save(&self, path: &Path, before: &Settings) -> io::Result<()> {
        self.save_while(path, before, || {})
    }

    /// [`Settings::save`]; `ready` runs once the new file only has to be put in place.
    fn save_while(
        &self,
        path: &Path,
        before: &Settings,
        mut ready: impl FnMut(),
    ) -> io::Result<()> {
        let mut found = Found::read(path)?;
        for left in (0..MAX_TRIES).rev() {
            let fields = self.over(&found, before)?;
            if matches!(&found, Found::Fields(there) if *there == fields) {
                return Ok(());
            }
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            if let Found::Other(bytes) = &found {
                fs::write(path.with_extension("json.bad"), bytes)?;
            }
            let new = NewFile::write(path, &serde_json::to_vec_pretty(&fields)?)?;
            ready();
            // Another Framecut may have saved since the file was read: its changes count too.
            let now = Found::read(path)?;
            if now == found || left == 0 {
                return new.replace(path);
            }
            found = now;
        }
        Ok(())
    }

    /// The fields of a file that holds `found`, with what changed since `before`. All of the
    /// settings where there were none.
    fn over(&self, found: &Found, before: &Settings) -> serde_json::Result<Map<String, Value>> {
        let Found::Fields(there) = found else {
            return self.fields();
        };
        let mut fields = there.clone();
        put_changes(&before.fields()?, &self.fields()?, &mut fields);
        // The list of projects is not this Framecut's alone.
        if self.recent != before.recent {
            let there = Settings::from_fields(there).0.recent;
            let recent = merged_recent(&before.recent, &self.recent, &there);
            fields.insert("recent".to_string(), serde_json::to_value(recent)?);
        }
        Ok(fields)
    }
}

/// How often a save starts again because another Framecut saved at the same moment.
const MAX_TRIES: usize = 5;

/// What is at the settings' path.
#[derive(Debug, PartialEq)]
enum Found {
    /// No file, or an empty one.
    Nothing,
    Fields(Map<String, Value>),
    /// Something that is no settings file: damaged, say.
    Other(Vec<u8>),
}

impl Found {
    fn read(path: &Path) -> io::Result<Found> {
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
            read => read?,
        };
        // Some editors put a byte order mark in front.
        let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if text.trim_ascii().is_empty() {
            return Ok(Found::Nothing);
        }
        Ok(serde_json::from_slice(text).map_or_else(|_| Found::Other(bytes), Found::Fields))
    }
}

/// A file written next to the one it is to replace, under a name no other running Framecut
/// uses. Deleted unless it does.
struct NewFile(PathBuf);

impl NewFile {
    fn write(path: &Path, bytes: &[u8]) -> io::Result<NewFile> {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let count = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("json.{}-{count}.tmp", std::process::id());
        let new = NewFile(path.with_extension(name));
        let mut file = fs::File::create(&new.0)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(new)
    }

    fn replace(self, path: &Path) -> io::Result<()> {
        fs::rename(&self.0, path)
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        // Gone already once it has replaced the other one.
        let _ = fs::remove_file(&self.0);
    }
}

/// `found` where it can be read (`reads` tells for a value in its place), else what can be of
/// it over `default`: the fields of a group and the entries of a list one by one. Adds the
/// name of every field with something unreadable to `unread`.
fn readable(
    default: &Value,
    found: &Value,
    name: &str,
    reads: &dyn Fn(&Value) -> bool,
    unread: &mut Vec<String>,
) -> Value {
    if reads(found) {
        return found.clone();
    }
    match (default, found) {
        (Value::Object(defaults), Value::Object(fields)) => {
            let with = |key: &str, value: Value| {
                let mut group = defaults.clone();
                group.insert(key.to_string(), value);
                Value::Object(group)
            };
            let mut group = defaults.clone();
            for (key, default) in defaults {
                if let Some(found) = fields.get(key) {
                    let name = match name {
                        "" => key.clone(),
                        _ => format!("{name}.{key}"),
                    };
                    let reads = |v: &Value| reads(&with(key, v.clone()));
                    let value = readable(default, found, &name, &reads, unread);
                    group.insert(key.clone(), value);
                }
            }
            Value::Object(group)
        }
        (Value::Array(_), Value::Array(entries)) => {
            unread.push(name.to_string());
            let alone = |e: &&Value| reads(&Value::Array(vec![(*e).clone()]));
            Value::Array(entries.iter().filter(alone).cloned().collect())
        }
        _ => {
            unread.push(name.to_string());
            default.clone()
        }
    }
}

/// Puts what differs from `before` in `now` into `there`, down to single fields.
fn put_changes(
    before: &Map<String, Value>,
    now: &Map<String, Value>,
    there: &mut Map<String, Value>,
) {
    for (key, now) in now {
        match (before.get(key), now, there.get_mut(key)) {
            (Some(before), now, _) if before == now => {}
            (Some(Value::Object(before)), Value::Object(now), Some(Value::Object(there))) => {
                put_changes(before, now, there);
            }
            _ => {
                there.insert(key.clone(), now.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("framecut-app-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn round_trip_and_first_launch() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("Framecut").join("settings.json");
        assert_eq!(Settings::load(&path), Settings::default());

        let mut s = Settings::default();
        s.layout.media_width = 333.0;
        s.layout.inspector_open = false;
        s.layout.track_header_width = 210.0;
        s.safe_guides = false;
        s.export = crate::delivery::ExportChoices {
            folder: Some(PathBuf::from("films")),
            preset: Some("share-1080p".into()),
            name: Some(("project".into(), "Trip".into())),
        };
        s.recent = vec![PathBuf::from("/films/Trip.framecut")];
        s.waveforms = false;
        s.save(&path, &Settings::default()).unwrap();
        assert_eq!(Settings::load(&path), s);
        assert_eq!(files(&path), ["settings.json"]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Settings that can't be written (JSON holds no path that isn't text) take nothing away.
    #[cfg(unix)]
    #[test]
    fn a_failed_save_leaves_the_file() {
        use std::os::unix::ffi::OsStrExt;
        let path = file_with("failed", r#"{"waveforms":false}"#);
        let before = Settings::load(&path);
        let mut now = before.clone();
        now.recent = vec![std::ffi::OsStr::from_bytes(b"\xff").into()];
        assert!(now.save(&path, &before).is_err());
        assert_eq!(fs::read(&path).unwrap(), br#"{"waveforms":false}"#);
        assert_eq!(files(&path), ["settings.json"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// The names in the settings' folder.
    fn files(settings: &Path) -> Vec<String> {
        let dir = fs::read_dir(settings.parent().unwrap()).unwrap();
        let mut names: Vec<String> = dir
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A settings file that holds `text`, in a folder of its own.
    fn file_with(name: &str, text: &str) -> PathBuf {
        let dir = temp_dir(name);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        fs::write(&path, text).unwrap();
        path
    }

    fn json_in(path: &Path) -> Value {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    fn recent(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn missing_fields_have_their_defaults() {
        let partial: Settings =
            serde_json::from_str(r#"{"layout":{"timeline_height":222},"future":1}"#).unwrap();
        assert_eq!(partial.layout.timeline_height, 222.0);
        assert_eq!(partial.layout.media_width, Layout::default().media_width);
        assert_eq!(partial.layout.track_header_width, 164.0);
        assert!(partial.waveforms, "on unless the user turned them off");
        assert!(partial.safe_guides);
    }

    /// One bad field costs its own value, wherever it is, and saving leaves it as it is.
    #[test]
    fn a_field_that_cannot_be_read_costs_only_itself() {
        let text = r#"{
            "layout": {"media_width": "wide", "timeline_height": 222, "inspector_open": false},
            "crash_dumps": true,
            "waveforms": "sometimes",
            "recent": ["a.framecut", {"path": "b"}, "c.framecut"],
            "export": {"folder": 5, "preset": "share-1080p", "name": ["one"]}
        }"#;
        let (settings, mut unread) = Settings::from_fields(&serde_json::from_str(text).unwrap());
        let expected = Settings {
            layout: Layout {
                timeline_height: 222.0,
                inspector_open: false,
                ..Layout::default()
            },
            crash_dumps: true,
            recent: recent(&["a.framecut", "c.framecut"]),
            export: ExportChoices {
                preset: Some("share-1080p".into()),
                ..ExportChoices::default()
            },
            ..Settings::default()
        };
        assert_eq!(settings, expected);
        unread.sort();
        let names = [
            "export.folder",
            "export.name",
            "layout.media_width",
            "recent",
            "waveforms",
        ];
        assert_eq!(unread, names, "what the log names");

        let path = file_with("field", text);
        let before = Settings::load(&path);
        assert_eq!(before, expected);
        let mut now = before.clone();
        now.layout.inspector_width = 300.0;
        now.export.folder = Some(PathBuf::from("films"));
        now.save(&path, &before).unwrap();
        let mut whole: Value = serde_json::from_str(text).unwrap();
        whole["layout"]["inspector_width"] = 300.0.into();
        whole["export"]["folder"] = "films".into();
        assert_eq!(json_in(&path), whole);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_group_that_is_no_group_has_its_defaults_until_changed() {
        let path = file_with("group", r#"{"layout": 7, "safe_guides": false}"#);
        let before = Settings::load(&path);
        assert_eq!(before.layout, Layout::default());
        assert!(!before.safe_guides);
        let mut now = before.clone();
        now.layout.media_open = false;
        now.save(&path, &before).unwrap();
        assert_eq!(Settings::load(&path), now);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_save_keeps_what_only_a_newer_version_knows() {
        let text = r#"{"theme": {"name": "dusk"}, "layout": {"scopes_height": 90}, "a/b": [1]}"#;
        let path = file_with("newer", text);
        let before = Settings::load(&path);
        assert_eq!(before, Settings::default());
        let mut now = before.clone();
        now.layout.media_width = 300.0;
        now.crash_dumps = true;
        now.save(&path, &before).unwrap();
        let mut whole: Value = serde_json::from_str(text).unwrap();
        whole["layout"]["media_width"] = 300.0.into();
        whole["crash_dumps"] = true.into();
        assert_eq!(json_in(&path), whole);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// Two running Framecuts: each one's save leaves what the other changed.
    #[test]
    fn a_save_changes_only_what_this_framecut_changed() {
        let path = file_with("two", r#"{"recent": ["old", "older"]}"#);
        let start = Settings::load(&path);

        let mut one = start.clone();
        one.layout.media_width = 300.0;
        one.waveforms = false;
        one.recent = recent(&["one", "old", "older"]);
        one.save(&path, &start).unwrap();

        let mut two = start.clone();
        two.layout.timeline_height = 400.0;
        two.recent = recent(&["two", "old"]);
        two.recent.push("older".into());
        two.save(&path, &start).unwrap();

        let both = Settings {
            layout: Layout {
                media_width: 300.0,
                timeline_height: 400.0,
                ..Layout::default()
            },
            waveforms: false,
            recent: recent(&["two", "one", "old", "older"]),
            ..Settings::default()
        };
        assert_eq!(Settings::load(&path), both);

        // Nothing changed since: the file isn't touched, whatever it holds by now.
        fs::write(&path, r#"{"waveforms":true}"#).unwrap();
        one.save(&path, &one.clone()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"waveforms":true}"#);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// Another Framecut saves between this one's read and its rename.
    #[test]
    fn saves_at_the_same_moment_both_count() {
        let path = file_with("race", "{}");
        let start = Settings::load(&path);
        let mut one = start.clone();
        one.layout.media_width = 300.0;
        let mut two = start.clone();
        two.safe_guides = false;
        let mut other = Some(|| two.save(&path, &start).unwrap());
        one.save_while(&path, &start, || {
            if let Some(save) = other.take() {
                save();
            }
        })
        .unwrap();
        let there = Settings::load(&path);
        assert_eq!((there.layout, there.safe_guides), (one.layout, false));
        assert_eq!(files(&path), ["settings.json"], "no temporary files stay");

        // One that saves all the time doesn't hold this one up.
        let mut width = 0;
        one.waveforms = false;
        one.save_while(&path, &start, || {
            width += 1;
            fs::write(&path, format!(r#"{{"layout":{{"media_width":{width}}}}}"#)).unwrap();
        })
        .unwrap();
        assert!(!Settings::load(&path).waveforms);
        assert_eq!(files(&path), ["settings.json"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_file_that_holds_no_settings_is_kept_aside() {
        for (i, text) in ["{not json", "[1, 2]", r#"{"waveforms": fal"#]
            .into_iter()
            .enumerate()
        {
            let path = file_with(&format!("damaged-{i}"), text);
            let before = Settings::load(&path);
            assert_eq!(before, Settings::default());
            assert_eq!(files(&path), ["settings.json"], "loading changes nothing");
            let mut now = before.clone();
            now.waveforms = false;
            now.save(&path, &before).unwrap();
            assert_eq!(Settings::load(&path), now);
            let bad = path.with_extension("json.bad");
            assert_eq!(fs::read_to_string(&bad).unwrap(), text);

            // There is one of them, however often it happens.
            fs::write(&path, "worse").unwrap();
            now.save(&path, &before).unwrap();
            assert_eq!(Settings::load(&path), now);
            assert_eq!(fs::read_to_string(&bad).unwrap(), "worse");
            assert_eq!(files(&path), ["settings.json", "settings.json.bad"]);
            let _ = fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn an_empty_file_and_a_byte_order_mark_are_fine() {
        let path = file_with("empty", " \n");
        let before = Settings::load(&path);
        assert_eq!(before, Settings::default());
        before.save(&path, &before).unwrap();
        assert_eq!(files(&path), ["settings.json"]);
        assert_eq!(Settings::load(&path), before);
        fs::write(&path, "\u{feff}{\"waveforms\": false}").unwrap();
        assert!(!Settings::load(&path).waveforms);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// What is there but can't be read is not replaced by this Framecut's values.
    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let dir = temp_dir("unreadable");
        let path = dir.join("settings.json");
        fs::create_dir_all(path.join("folder")).unwrap();
        let before = Settings::load(&path);
        assert_eq!(before, Settings::default());
        let mut now = before.clone();
        now.waveforms = false;
        assert!(now.save(&path, &before).is_err());
        assert!(path.join("folder").is_dir());
        assert_eq!(files(&path), ["settings.json"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clamping_keeps_room_for_the_viewer() {
        let l = Layout {
            media_width: 5000.0,
            inspector_width: 10.0,
            timeline_height: f32::NAN,
            ..Layout::default()
        }
        .clamped(1400.0, 800.0);
        assert_eq!(l.inspector_width, MIN_INSPECTOR);
        assert!(l.media_width <= (1400.0 - MIN_VIEWER_WIDTH) / 2.0);
        assert_eq!(l.timeline_height, Layout::default().timeline_height);
        let tiny = Layout::default().clamped(200.0, 100.0);
        assert_eq!(tiny.timeline_height, MIN_TIMELINE);
        assert_eq!(tiny.media_width, MIN_SIDE_PANEL);
        assert_eq!(tiny.inspector_width, MIN_INSPECTOR);
    }

    #[test]
    fn track_headers_keep_room_for_their_buttons() {
        let clamped = |track_header_width| {
            let layout = Layout {
                track_header_width,
                ..Layout::default()
            };
            layout.clamped(1400.0, 800.0).track_header_width
        };
        assert_eq!(clamped(40.0), 116.0);
        assert_eq!(clamped(900.0), 260.0);
        assert_eq!(clamped(199.6), 200.0, "whole pixels");
        assert_eq!(clamped(f32::NAN), 164.0);
    }
}
