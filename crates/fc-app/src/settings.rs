//! Small per-user settings: panel sizes, which panels are open, where the last export went,
//! and whether waveforms are shown and crash dumps written.
//!
//! Stored as JSON in the user's config directory (`<config>/Framecut/settings.json`). Missing
//! or unreadable files fall back to defaults; unknown fields are ignored so older and newer
//! builds can share the file. Written only when the user changes one (end of a divider drag,
//! a panel toggle, a setting, an export), never on a timer.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::delivery::ExportChoices;

/// Panel sizes in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub media_width: f32,
    pub inspector_width: f32,
    pub timeline_height: f32,
    pub media_open: bool,
    pub inspector_open: bool,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            media_width: 260.0,
            inspector_width: 290.0,
            timeline_height: 300.0,
            media_open: true,
            inspector_open: true,
        }
    }
}

pub const MIN_SIDE_PANEL: f32 = 180.0;
/// The inspector holds the grade sliders, which need room for a label, a track and a value.
pub const MIN_INSPECTOR: f32 = 240.0;
pub const MIN_TIMELINE: f32 = 140.0;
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
    pub export: ExportChoices,
    /// The timeline shows the waveforms of its audio clips.
    pub waveforms: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            layout: Layout::default(),
            crash_dumps: false,
            export: ExportChoices::default(),
            waveforms: true,
        }
    }
}

impl Settings {
    /// `<config dir>/Framecut/settings.json`, or `None` if the platform has no config dir.
    pub fn default_path() -> Option<PathBuf> {
        crate::paths::config_dir().map(|d| d.join("settings.json"))
    }

    /// Reads settings; returns defaults when the file is missing or invalid. The flag tells
    /// whether a settings file existed (false on first launch).
    pub fn load(path: &Path) -> (Settings, bool) {
        match fs::read_to_string(path) {
            Ok(text) => (serde_json::from_str(&text).unwrap_or_default(), true),
            Err(_) => (Settings::default(), false),
        }
    }

    /// Writes atomically: a temporary file next to the target, then a rename.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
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
        let (s, existed) = Settings::load(&path);
        assert!(!existed);
        assert_eq!(s, Settings::default());

        let mut s = Settings::default();
        s.layout.media_width = 333.0;
        s.layout.inspector_open = false;
        s.export = crate::delivery::ExportChoices {
            folder: Some(PathBuf::from("films")),
            preset: Some("share-1080p".into()),
            name: Some(("project".into(), "Trip".into())),
        };
        s.waveforms = false;
        s.save(&path).unwrap();
        let (loaded, existed) = Settings::load(&path);
        assert!(existed);
        assert_eq!(loaded, s);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_unknown_and_corrupt_files() {
        let partial: Settings =
            serde_json::from_str(r#"{"layout":{"timeline_height":222},"future":1}"#).unwrap();
        assert_eq!(partial.layout.timeline_height, 222.0);
        assert_eq!(partial.layout.media_width, Layout::default().media_width);
        assert!(partial.waveforms, "on unless the user turned them off");

        let dir = temp_dir("corrupt");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        fs::write(&path, "{not json").unwrap();
        let (s, existed) = Settings::load(&path);
        assert!(existed);
        assert_eq!(s, Settings::default());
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
}
