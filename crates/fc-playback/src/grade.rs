//! Clip grades stored as timeline operations.
//!
//! A clip's grade is a versioned [`Operation`] of kind [`GRADE_KIND`]. Unknown fields are
//! ignored here and preserved by the timeline, so newer projects still open.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

/// Loads LUT files once and shares them.
#[derive(Debug, Default)]
pub struct LutCache {
    luts: Mutex<HashMap<PathBuf, Option<Arc<Lut3d>>>>,
}

impl LutCache {
    /// Uses `lut` for `path` from now on, whatever the file holds later: an export loads its
    /// LUTs once, strictly, and keeps them for the whole job.
    pub fn insert(&self, path: impl Into<PathBuf>, lut: Arc<Lut3d>) {
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(path.into(), Some(lut));
    }

    pub fn get(&self, path: &Path) -> Option<Arc<Lut3d>> {
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(path.to_path_buf())
            .or_insert_with(|| match CubeLut::load(path) {
                Ok(CubeLut::ThreeD(l)) => Some(Arc::new(l)),
                _ => None,
            })
            .clone()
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
    fn unknown_fields_are_ignored() {
        let mut op = GradeParams::default().to_operation(1);
        op.params["future_knob"] = serde_json::json!(3);
        assert!(GradeParams::from_operations(&[op]).is_some());
    }
}
