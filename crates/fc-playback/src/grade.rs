//! Clip grades stored as timeline operations.
//!
//! A clip's grade is a versioned [`Operation`] of kind [`GRADE_KIND`]. Unknown fields are
//! ignored here and preserved by the timeline, so newer projects still open.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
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
/// is there or has changed. No lock is held while a file is read: a thread that must not wait
/// asks with [`LutCache::try_settings`].
#[derive(Debug, Default)]
pub struct LutCache {
    luts: Mutex<HashMap<PathBuf, Loaded>>,
    /// Files being loaded now, by some thread in [`LutCache::get`].
    loading: Mutex<HashSet<PathBuf>>,
    loaded: Condvar,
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
    /// Uses `lut` for `path` from now on, whatever the file holds later: an export loads its
    /// LUTs once, strictly, and keeps them for the whole job.
    pub fn insert(&self, path: impl Into<PathBuf>, lut: Arc<Lut3d>) {
        let mut map = self.luts.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(path.into(), Loaded::Lut(lut));
    }

    /// The LUT in the file at `path`, loaded now if it wasn't yet (waiting when another thread
    /// is loading it). `None` when it can't be read or holds no 3D LUT; the file is looked at
    /// again the next time.
    pub fn get(&self, path: &Path) -> Option<Arc<Lut3d>> {
        let mut loading = self.loading.lock().unwrap_or_else(|e| e.into_inner());
        let mut waited = false;
        loop {
            match self.peek(path) {
                Some(Some(lut)) => return Some(lut),
                // The thread that was loading it has just looked.
                Some(None) if waited => return None,
                _ => {}
            }
            if loading.insert(path.to_path_buf()) {
                break;
            }
            loading = self.loaded.wait(loading).unwrap_or_else(|e| e.into_inner());
            waited = true;
        }
        drop(loading);
        let _done = Loading { cache: self, path };
        // Looked at before the file is read: one replaced meanwhile is tried again.
        let state = file_state(path);
        if matches!(self.luts().get(path), Some(Loaded::Failed(then)) if *then == state) {
            return None;
        }
        let (loaded, lut) = match CubeLut::load(path) {
            Ok(CubeLut::ThreeD(l)) => {
                let lut = Arc::new(l);
                (Loaded::Lut(Arc::clone(&lut)), Some(lut))
            }
            _ => (Loaded::Failed(state), None),
        };
        self.luts().insert(path.to_path_buf(), loaded);
        lut
    }

    /// Keeps the file at `path` from being loaded until the answer is dropped.
    #[cfg(test)]
    pub(crate) fn hold<'a>(&'a self, path: &'a Path) -> impl Drop + 'a {
        let mut loading = self.loading.lock().unwrap();
        assert!(loading.insert(path.to_path_buf()), "loading already");
        Loading { cache: self, path }
    }

    fn luts(&self) -> MutexGuard<'_, HashMap<PathBuf, Loaded>> {
        self.luts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What [`LutCache::get`] answered for `path` last, if it was asked before. Never reads the
    /// file or waits.
    pub(crate) fn peek(&self, path: &Path) -> Option<Option<Arc<Lut3d>>> {
        self.luts().get(path).map(|loaded| match loaded {
            Loaded::Lut(lut) => Some(Arc::clone(lut)),
            Loaded::Failed(_) => None,
        })
    }

    /// [`LutCache::settings`] without loading anything or waiting: `None` while the grade's LUT
    /// isn't loaded.
    pub fn try_settings(&self, params: &GradeParams) -> Option<GradeSettings> {
        match params.lut.as_deref() {
            Some(path) => self.peek(path).map(|lut| settings_with(params, lut)),
            None => Some(settings_with(params, None)),
        }
    }

    /// `params` with its LUT, loaded now if need be ([`LutCache::get`]).
    pub fn settings(&self, params: &GradeParams) -> GradeSettings {
        settings_with(params, params.lut.as_deref().and_then(|p| self.get(p)))
    }
}

fn settings_with(params: &GradeParams, lut: Option<Arc<Lut3d>>) -> GradeSettings {
    GradeSettings {
        exposure_stops: params.exposure,
        temperature: params.temperature,
        tint: params.tint,
        look: Look {
            contrast: params.contrast,
            pivot: 0.18,
            saturation: params.saturation,
        },
        lut: lut.map(|lut| LutSetup {
            lut,
            strength: params.lut_strength,
            input: params.lut_input().unwrap_or(LutInput::SourceLog),
        }),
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
