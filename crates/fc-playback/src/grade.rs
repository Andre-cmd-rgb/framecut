//! Clip grades stored as timeline operations.
//!
//! A clip's grade is a versioned [`Operation`] of kind [`GRADE_KIND`]. Unknown fields are
//! ignored here and preserved by the timeline, so newer projects still open.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use fc_color::{CubeLut, Look, Lut3d};
use fc_render::{GradeSettings, LutInput, LutSetup};
use fc_timeline::Operation;

use crate::resolve::FileVersion;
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

/// What LUTs nobody shows any more may take in memory: ten of 65³ points. Going back to one
/// (undoing, comparing a few) then doesn't read its file again.
const SPARE_BYTES: usize = 64 << 20;

/// Loads LUT files once and shares them, and again when a file has changed or its LUT was let
/// go of. No lock is held while a file is looked at or read: a thread that must not wait asks
/// with [`LutCache::try_settings`].
#[derive(Debug)]
pub struct LutCache {
    luts: Mutex<Luts>,
    /// [`SPARE_BYTES`], or less in tests.
    spare: usize,
    /// Files being loaded now, by some thread in [`LutCache::get`].
    loading: Mutex<HashSet<PathBuf>>,
    loaded: Condvar,
}

impl Default for LutCache {
    fn default() -> Self {
        LutCache {
            luts: Mutex::default(),
            spare: SPARE_BYTES,
            loading: Mutex::default(),
            loaded: Condvar::new(),
        }
    }
}

#[derive(Debug, Default)]
struct Luts {
    files: HashMap<PathBuf, Loaded>,
    /// Counts loads and uses, to tell which LUT was used last.
    uses: u64,
}

impl Luts {
    fn next_use(&mut self) -> u64 {
        self.uses += 1;
        self.uses
    }

    /// Forgets the files whose LUTs nobody else holds, those used longest ago first, until the
    /// rest of such LUTs fit in `spare` bytes. Returns the LUTs, to free them without the lock.
    fn let_go(&mut self, spare: usize) -> Vec<Arc<Lut3d>> {
        let unused = |loaded: &Loaded| match loaded {
            Loaded::File { lut, used, .. } => {
                let lut = lut.as_ref().filter(|l| Arc::strong_count(l) == 1)?;
                Some((*used, size_of_val(lut.table())))
            }
            Loaded::Kept(_) => None,
        };
        let mut gone = Vec::new();
        loop {
            let all = self
                .files
                .iter()
                .filter_map(|(path, l)| Some((path, unused(l)?)));
            let bytes: usize = all.clone().map(|(_, (_, bytes))| bytes).sum();
            let oldest = all.min_by_key(|(_, (used, _))| *used);
            let Some((path, _)) = oldest.filter(|_| bytes > spare) else {
                return gone;
            };
            let path = path.clone();
            if let Some(Loaded::File { lut, .. }) = self.files.remove(&path) {
                gone.extend(lut);
            }
        }
    }
}

#[derive(Debug)]
enum Loaded {
    /// An export's: it stays, whatever the file holds.
    Kept(Arc<Lut3d>),
    File {
        /// The last one the file held, if it ever held one.
        lut: Option<Arc<Lut3d>>,
        /// What was there when it was read last.
        version: Option<FileVersion>,
        /// Whether that was a LUT.
        usable: bool,
        /// [`Luts::uses`] when it was read or asked for last.
        used: u64,
    },
}

/// Whether both are the same loaded LUT, or none.
pub(crate) fn same_lut(a: Option<&Arc<Lut3d>>, b: Option<&Arc<Lut3d>>) -> bool {
    a.map(Arc::as_ptr) == b.map(Arc::as_ptr)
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
        self.luts().files.insert(path.into(), Loaded::Kept(lut));
    }

    /// The LUT in the file at `path`, read now if it wasn't yet or has changed since (waiting
    /// when another thread is reading it). While the file is gone or holds no 3D LUT (another
    /// program may be writing it), the one it held before, if it is still loaded; `None` if
    /// there was none.
    pub fn get(&self, path: &Path) -> Option<Arc<Lut3d>> {
        let mut loading = self.loading.lock().unwrap_or_else(|e| e.into_inner());
        let mut waited = false;
        while !loading.insert(path.to_path_buf()) {
            loading = self.loaded.wait(loading).unwrap_or_else(|e| e.into_inner());
            waited = true;
        }
        drop(loading);
        let _done = Loading { cache: self, path };
        if waited && let Some(lut) = self.peek(path) {
            // The thread that was loading it has just looked.
            return lut;
        }
        // Looked at before the file is read: one replaced meanwhile is read again.
        let version = FileVersion::read(path);
        let before = match self.luts().files.get(path) {
            Some(Loaded::Kept(lut)) => return Some(Arc::clone(lut)),
            Some(Loaded::File {
                lut, version: then, ..
            }) if *then == version => return lut.clone(),
            Some(Loaded::File { lut, .. }) => lut.clone(),
            None => None,
        };
        let read = match CubeLut::load(path) {
            Ok(CubeLut::ThreeD(l)) => Some(Arc::new(l)),
            _ => None,
        };
        let usable = read.is_some();
        let lut = read.or(before);
        let mut luts = self.luts();
        let used = luts.next_use();
        let loaded = Loaded::File {
            lut: lut.clone(),
            version,
            usable,
            used,
        };
        let old = luts.files.insert(path.to_path_buf(), loaded);
        // The caller holds this one.
        let gone = luts.let_go(self.spare);
        drop(luts);
        drop((old, gone));
        lut
    }

    /// Every file whose LUT is loaded, and every one that held none.
    pub(crate) fn files(&self) -> Vec<PathBuf> {
        self.luts().files.keys().cloned().collect()
    }

    /// Whether the file at `path` held no LUT when it was read last.
    pub(crate) fn has_failed(&self, path: &Path) -> bool {
        matches!(
            self.luts().files.get(path),
            Some(Loaded::File { usable: false, .. })
        )
    }

    /// Keeps the file at `path` from being loaded until the answer is dropped.
    #[cfg(test)]
    pub(crate) fn hold<'a>(&'a self, path: &'a Path) -> impl Drop + 'a {
        let mut loading = self.loading.lock().unwrap();
        assert!(loading.insert(path.to_path_buf()), "loading already");
        Loading { cache: self, path }
    }

    fn luts(&self) -> MutexGuard<'_, Luts> {
        self.luts.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What [`LutCache::get`] answered for `path` last. `None` if it wasn't asked yet, or the
    /// LUT was let go of since. Never reads the file or waits.
    pub(crate) fn peek(&self, path: &Path) -> Option<Option<Arc<Lut3d>>> {
        self.luts().files.get(path).map(|loaded| match loaded {
            Loaded::Kept(lut) => Some(Arc::clone(lut)),
            Loaded::File { lut, .. } => lut.clone(),
        })
    }

    /// [`LutCache::settings`] without loading anything or waiting: `None` while the grade's LUT
    /// isn't loaded.
    pub fn try_settings(&self, params: &GradeParams) -> Option<GradeSettings> {
        let Some(path) = params.lut.as_deref() else {
            return Some(settings_with(params, None));
        };
        {
            let mut luts = self.luts();
            let now = luts.next_use();
            if let Some(Loaded::File { used, .. }) = luts.files.get_mut(path) {
                *used = now;
            }
        }
        self.peek(path).map(|lut| settings_with(params, lut))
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
    fn luts_nobody_uses_are_let_go_of() {
        let dir = std::env::temp_dir().join(format!("framecut-spare-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rows = "0 0 0\n".repeat(8);
        let grade = |name: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("LUT_3D_SIZE 2\n{rows}")).unwrap();
            GradeParams {
                lut: Some(path),
                ..Default::default()
            }
        };
        let [a, b, c, d, e] = ["a", "b", "c", "d", "e"].map(|n| grade(&format!("{n}.cube")));
        // Room for two that nobody uses.
        let one = 8 * size_of::<[f64; 3]>();
        let cache = LutCache {
            spare: 2 * one,
            ..LutCache::default()
        };
        let load = |g: &GradeParams| cache.settings(g).lut.expect("a LUT").lut;
        let loaded = |g: &GradeParams| cache.peek(g.lut.as_deref().unwrap()).is_some();
        let on_screen = load(&a);
        for g in [&b, &c, &d] {
            load(g);
        }
        // The one read last was in use while it was read.
        assert!([&a, &b, &c, &d].into_iter().all(loaded));
        // Using one again keeps it longer than one used since it was read.
        assert!(cache.try_settings(&b).is_some());
        load(&e);
        assert!(!loaded(&c), "used longest ago");
        assert!([&a, &b, &d, &e].into_iter().all(loaded));
        load(&c);
        assert!(!loaded(&d) && loaded(&b) && loaded(&e));
        assert!(Arc::ptr_eq(&load(&a), &on_screen), "never one in use");
        // One let go of is asked for like one that was never loaded.
        assert!(cache.try_settings(&d).is_none());
        assert_eq!(cache.files().len(), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lut_replaced_on_disk_is_read_again() {
        let path = std::env::temp_dir().join(format!("framecut-new-{}.cube", std::process::id()));
        let write = |v: &str| {
            let rows = format!("{v} {v} {v}\n").repeat(8);
            std::fs::write(&path, format!("TITLE \"{v}\"\nLUT_3D_SIZE 2\n{rows}")).unwrap();
        };
        let cache = LutCache::default();
        write("0.0");
        let old = cache.get(&path).unwrap();
        // Half written: the old one until all of it is there.
        std::fs::write(&path, "LUT_3D_SIZE 2\n0 0 0\n").unwrap();
        assert!(Arc::ptr_eq(&cache.get(&path).unwrap(), &old));
        assert!(cache.has_failed(&path));
        write("0.123456");
        let new = cache.get(&path).unwrap();
        assert!(!Arc::ptr_eq(&old, &new), "the old LUT is kept");
        assert!(!cache.has_failed(&path));
        // An export keeps the one it started with.
        cache.insert(&path, Arc::clone(&old));
        assert!(Arc::ptr_eq(&cache.get(&path).unwrap(), &old));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let mut op = GradeParams::default().to_operation(1);
        op.params["future_knob"] = serde_json::json!(3);
        assert!(GradeParams::from_operations(&[op]).is_some());
    }
}
