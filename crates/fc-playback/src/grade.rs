//! Clip grades stored as timeline operations.
//!
//! A clip's grade is a versioned [`Operation`] of kind [`GRADE_KIND`]. Unknown fields are
//! ignored here and preserved by the timeline, so newer projects still open.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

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
}

/// Loads LUT files once and shares them. No lock is held while a file loads: a thread that
/// must not wait asks with [`LutCache::try_settings`].
#[derive(Debug, Default)]
pub struct LutCache {
    luts: Mutex<HashMap<PathBuf, Option<Arc<Lut3d>>>>,
    /// Files being loaded now, by some thread in [`LutCache::get`].
    loading: Mutex<HashSet<PathBuf>>,
    loaded: Condvar,
}

/// Ends the load of a file when dropped, even by a panic, so nobody waits for it for ever.
struct Loading<'a> {
    cache: &'a LutCache,
    path: &'a Path,
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        let mut loading = self.cache.loading.lock().unwrap_or_else(|e| e.into_inner());
        loading.remove(self.path);
        drop(loading);
        self.cache.loaded.notify_all();
    }
}

impl LutCache {
    /// The LUT in the file at `path`, loaded now if it wasn't yet (waiting when another thread
    /// is loading it). `None` when it can't be read or holds no 3D LUT.
    pub fn get(&self, path: &Path) -> Option<Arc<Lut3d>> {
        let mut loading = self.loading.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(known) = self.peek(path) {
                return known;
            }
            if loading.insert(path.to_path_buf()) {
                break;
            }
            loading = self.loaded.wait(loading).unwrap_or_else(|e| e.into_inner());
        }
        drop(loading);
        let _done = Loading { cache: self, path };
        let lut = match CubeLut::load(path) {
            Ok(CubeLut::ThreeD(l)) => Some(Arc::new(l)),
            _ => None,
        };
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(path.to_path_buf()).or_insert(lut).clone()
    }

    /// What [`LutCache::get`] answered for `path`, if it was asked before. Never loads or waits.
    fn peek(&self, path: &Path) -> Option<Option<Arc<Lut3d>>> {
        let map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.get(path).cloned()
    }

    /// [`LutCache::settings`] without loading anything or waiting: `None` while the grade's LUT
    /// isn't loaded.
    pub fn try_settings(&self, params: &GradeParams) -> Option<GradeSettings> {
        match params.lut.as_deref() {
            Some(path) => self.peek(path).map(|_| self.settings(params)),
            None => Some(self.settings(params)),
        }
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
                    input: if params.lut_input == "display" {
                        LutInput::Display
                    } else {
                        LutInput::SourceLog
                    },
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
    fn luts_load_once_and_asking_without_waiting_never_loads() {
        let dir = std::env::temp_dir().join(format!("framecut-luts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("identity.cube");
        std::fs::write(
            &path,
            "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
        )
        .unwrap();
        let luts = LutCache::default();
        let g = GradeParams {
            lut: Some(path.clone()),
            ..Default::default()
        };
        assert!(luts.try_settings(&g).is_none(), "not loaded yet");
        assert!(luts.try_settings(&GradeParams::default()).is_some());
        // Threads asking at once share one load.
        let loaded: Vec<_> = std::thread::scope(|s| {
            let asks: Vec<_> = (0..4).map(|_| s.spawn(|| luts.get(&path))).collect();
            asks.into_iter().map(|a| a.join().unwrap()).collect()
        });
        let first = loaded[0].clone().expect("a 3D LUT");
        assert!(
            loaded
                .iter()
                .all(|l| Arc::ptr_eq(l.as_ref().unwrap(), &first))
        );
        let lut = luts.try_settings(&g).unwrap().lut.expect("loaded now");
        assert!(Arc::ptr_eq(&lut.lut, &first));
        // A file that can't be read is an answer too, not a load still to come.
        let missing = GradeParams {
            lut: Some(dir.join("missing.cube")),
            ..Default::default()
        };
        assert!(luts.get(missing.lut.as_deref().unwrap()).is_none());
        assert!(luts.try_settings(&missing).unwrap().lut.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let mut op = GradeParams::default().to_operation(1);
        op.params["future_knob"] = serde_json::json!(3);
        assert!(GradeParams::from_operations(&[op]).is_some());
    }
}
