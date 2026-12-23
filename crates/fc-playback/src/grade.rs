//! Clip grades stored as timeline operations.
//!
//! A clip's grade is a versioned [`Operation`] of kind [`GRADE_KIND`]. Unknown fields are
//! ignored here and preserved by the timeline, so newer projects still open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use fc_color::{CubeLut, Look, Lut3d};
use fc_render::{GradeSettings, LutInput, LutSetup};
use fc_timeline::Operation;
use serde::{Deserialize, Serialize};

pub const GRADE_KIND: &str = "framecut.grade";
pub const GRADE_VERSION: u32 = 1;

/// The parameters saved for a grade (version 1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GradeParams {
    pub exposure: f64,
    pub temperature: f64,
    pub tint: f64,
    pub contrast: f64,
    pub saturation: f64,
    /// A `.cube` file, by path.
    pub lut: Option<PathBuf>,
    pub lut_strength: f64,
    /// `"log"` (camera log in, display out) or `"display"`.
    pub lut_input: String,
}

impl Default for GradeParams {
    fn default() -> Self {
        GradeParams {
            exposure: 0.0,
            temperature: 0.0,
            tint: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            lut: None,
            lut_strength: 1.0,
            lut_input: "log".into(),
        }
    }
}

impl GradeParams {
    pub fn to_operation(&self, id: u64) -> Operation {
        Operation::new(
            id,
            GRADE_KIND,
            GRADE_VERSION,
            serde_json::to_value(self).expect("grade params serialize"),
        )
    }

    /// The grade on a clip, if any. Later versions are read as far as their known fields go.
    pub fn from_operations(ops: &[Operation]) -> Option<GradeParams> {
        let op = ops.iter().rev().find(|o| o.kind == GRADE_KIND)?;
        serde_json::from_value(op.params.clone()).ok()
    }

    /// Where the LUT reads the picture, or `None` for a `lut_input` this build doesn't know.
    pub fn lut_input(&self) -> Option<LutInput> {
        match self.lut_input.as_str() {
            "log" => Some(LutInput::SourceLog),
            "display" => Some(LutInput::Display),
            _ => None,
        }
    }
}

/// Loads LUT files once and shares them. One that can't be used is tried again once its file
/// is there or has changed.
#[derive(Debug, Default)]
pub struct LutCache {
    luts: Mutex<HashMap<PathBuf, Loaded>>,
}

#[derive(Debug)]
enum Loaded {
    Lut(Arc<Lut3d>),
    /// What was there when it could not be used.
    Failed(FileState),
}

/// A file's size and modified time; `None` without a file.
type FileState = Option<(u64, Option<SystemTime>)>;

fn file_state(path: &Path) -> FileState {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

impl LutCache {
    /// Uses `lut` for `path` from now on, whatever the file holds later: an export loads its
    /// LUTs once, strictly, and keeps them for the whole job.
    pub fn insert(&self, path: impl Into<PathBuf>, lut: Arc<Lut3d>) {
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(path.into(), Loaded::Lut(lut));
    }

    pub fn get(&self, path: &Path) -> Option<Arc<Lut3d>> {
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(path) {
            Some(Loaded::Lut(l)) => return Some(Arc::clone(l)),
            Some(Loaded::Failed(then)) if *then == file_state(path) => return None,
            Some(Loaded::Failed(_)) | None => {}
        }
        // Looked at before the file is read: one replaced meanwhile is tried again.
        let state = file_state(path);
        let (loaded, lut) = match CubeLut::load(path) {
            Ok(CubeLut::ThreeD(l)) => {
                let lut = Arc::new(l);
                (Loaded::Lut(Arc::clone(&lut)), Some(lut))
            }
            _ => (Loaded::Failed(state), None),
        };
        map.insert(path.to_path_buf(), loaded);
        lut
    }

    pub fn settings(&self, params: &GradeParams) -> GradeSettings {
        GradeSettings {
            exposure_stops: params.exposure,
            temperature: params.temperature,
            tint: params.tint,
            look: Look {
                contrast: params.contrast,
                pivot: 0.18,
                saturation: params.saturation,
            },
            lut: params
                .lut
                .as_deref()
                .and_then(|p| self.get(p))
                .map(|lut| LutSetup {
                    lut,
                    strength: params.lut_strength,
                    input: params.lut_input().unwrap_or(LutInput::SourceLog),
                }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_operations() {
        let g = GradeParams {
            exposure: 0.5,
            saturation: 1.2,
            ..Default::default()
        };
        let op = g.to_operation(7);
        assert_eq!(GradeParams::from_operations(&[op]).unwrap(), g);
        assert!(GradeParams::from_operations(&[]).is_none());
    }

    #[test]
    fn an_inserted_lut_replaces_the_file() {
        let luts = LutCache::default();
        let path = Path::new("no-such-folder/look.cube");
        assert!(luts.get(path).is_none(), "nothing there");
        let lut = Arc::new(Lut3d::identity(2).unwrap());
        luts.insert(path, lut.clone());
        assert!(Arc::ptr_eq(&luts.get(path).unwrap(), &lut));
        let mut g = GradeParams {
            lut: Some(path.into()),
            lut_input: "display".into(),
            ..Default::default()
        };
        let setup = luts.settings(&g).lut.unwrap();
        assert_eq!(setup.input, LutInput::Display);
        assert!(Arc::ptr_eq(&setup.lut, &lut));
        g.lut_input = "scene".into();
        assert_eq!(g.lut_input(), None, "a mode from a newer build");
    }

    #[test]
    fn a_lut_that_comes_back_is_used() {
        let path = std::env::temp_dir().join(format!("framecut-lut-{}.cube", std::process::id()));
        let cache = LutCache::default();
        assert!(cache.get(&path).is_none(), "missing");
        std::fs::write(&path, "not a LUT").unwrap();
        assert!(cache.get(&path).is_none() && cache.get(&path).is_none());
        let corners = "0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";
        std::fs::write(&path, format!("LUT_3D_SIZE 2\n{corners}")).unwrap();
        let lut = cache.get(&path).expect("read again");
        std::fs::remove_file(&path).unwrap();
        let again = cache.get(&path).expect("kept");
        assert!(Arc::ptr_eq(&lut, &again), "loaded once");
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let mut op = GradeParams::default().to_operation(1);
        op.params["future_knob"] = serde_json::json!(3);
        assert!(GradeParams::from_operations(&[op]).is_some());
    }
}
