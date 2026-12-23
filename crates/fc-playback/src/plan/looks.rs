//! Look slots: each file clip's grade applied to the source it plays from.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use fc_color::Lut3d;
use fc_core::ClipId;
use fc_render::{ColorSetup, GradeSettings};

use super::program::next_rev;
use super::{Input, LookIx, Program, ProgramId, Slot, SourceEntry, SourceId, Sources};
use crate::grade::{GradeParams, LutCache, same_lut};

/// Identity of a loaded 3D LUT's contents, for a backend's LUT cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LutId(pub u64);

/// How one file side is graded: the source's color setup and the clip's grade.
#[derive(Debug, Clone)]
pub struct Appearance {
    /// Revision of the clip's grade, interned: the same while its operations stay the same,
    /// across programs too.
    pub rev: u64,
    /// The source whose color setup applies.
    pub source: SourceId,
    pub color: ColorSetup,
    pub grade: GradeSettings,
    pub lut_id: Option<LutId>,
}

impl Appearance {
    /// A split can give unchanged settings a new clip and revision. Conversely, reloading
    /// the LUT at the same path can change pixels without changing the saved grade.
    pub(super) fn same_look(&self, other: &Self) -> bool {
        let (a, b) = (&self.grade, &other.grade);
        let lut = match (&a.lut, &b.lut) {
            (None, None) => true,
            (Some(x), Some(y)) => {
                Arc::ptr_eq(&x.lut, &y.lut) && x.input == y.input && x.strength == y.strength
            }
            _ => false,
        };
        self.source == other.source
            && lut
            && a.exposure_stops == b.exposure_stops
            && a.temperature == b.temperature
            && a.tint == b.tint
            && a.look == b.look
    }
}

/// The appearances of a program's look slots, built as slots first need them (loading LUTs
/// through the [`LutCache`]), on the decode or render worker.
///
/// Cloning shares the appearances, so a snapshot for the present thread costs little.
#[derive(Debug, Clone, Default)]
pub struct LookTable {
    program: ProgramId,
    entries: Vec<Option<Arc<Appearance>>>,
    luts: Vec<(Weak<Lut3d>, LutId)>,
}

/// The file sides of `slot` that resolve to a source: their clip, look and source.
fn files<'a>(
    slot: &'a Slot,
    sources: &'a Sources,
) -> impl Iterator<Item = (ClipId, LookIx, &'a SourceEntry)> {
    let sides = slot.layers.iter().flat_map(|l| l.sides());
    sides.filter_map(|side| {
        let Input::File { picture, look, .. } = side.input else {
            return None;
        };
        let request = slot.requests.get(usize::from(picture.0))?;
        Some((side.clip, look, sources.get(request.source?)?))
    })
}

impl LookTable {
    /// An empty table for `program`. LUT IDs carry over from `previous`, so a backend keeps
    /// its uploaded LUTs across an edit.
    pub fn new(program: &Program, previous: Option<&LookTable>) -> LookTable {
        LookTable {
            program: program.id(),
            entries: vec![None; program.looks()],
            luts: previous
                .into_iter()
                .flat_map(|p| &p.luts)
                .filter(|(lut, _)| lut.strong_count() > 0)
                .cloned()
                .collect(),
        }
    }

    pub fn program(&self) -> ProgramId {
        self.program
    }

    pub fn get(&self, look: LookIx) -> Option<&Appearance> {
        self.entries.get(look.0 as usize)?.as_deref()
    }

    /// Builds the appearances `slot` needs that are missing or out of date (another source,
    /// another grade revision). Returns whether any changed. A slot from another program is
    /// left alone.
    pub fn prepare(
        &mut self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        luts: &LutCache,
    ) -> bool {
        self.update(slot, program, sources, None, luts, |grade| {
            Some(luts.settings(grade))
        })
    }

    /// As [`LookTable::prepare`], for playback: never reads a LUT file. While a grade's LUT
    /// isn't loaded, the clip keeps the look it has on the same source, in this table or (just
    /// after an edit) in `before`'s program, and `loading` gets the file; call again once it is
    /// loaded. A clip without a look yet gets none ([`LookTable::has_looks`]).
    pub(crate) fn prepare_live(
        &mut self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        before: Option<(&Program, &LookTable)>,
        luts: &LutCache,
        loading: &mut Vec<PathBuf>,
    ) -> bool {
        self.update(slot, program, sources, before, luts, |grade| {
            let settings = luts.try_settings(grade);
            if settings.is_none()
                && let Some(path) = &grade.lut
                && !loading.contains(path)
            {
                loading.push(path.clone());
            }
            settings
        })
    }

    /// Whether every file in `slot` that has a source has a look for it, if perhaps an earlier
    /// one. True for a slot from another program, which gets none here.
    pub(crate) fn has_looks(&self, slot: &Slot, sources: &Sources) -> bool {
        slot.program != self.program
            || files(slot, sources).all(|(_, look, source)| {
                let entry = &self.entries[look.0 as usize];
                entry.as_ref().is_some_and(|a| a.source == source.id)
            })
    }

    /// Whether [`LookTable::prepare`] has nothing to do for `slot`.
    pub(crate) fn is_ready(
        &self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        luts: &LutCache,
    ) -> bool {
        slot.program != self.program
            || files(slot, sources).all(|(_, look, source)| {
                program
                    .grade(look)
                    .is_none_or(|grade| self.is_current(look, source.id, grade, luts))
            })
    }

    /// Whether the entry of `look` is made for `source` from the grade as it is now.
    fn is_current(
        &self,
        look: LookIx,
        source: SourceId,
        (grade, rev): (Option<&GradeParams>, u64),
        luts: &LutCache,
    ) -> bool {
        let entry = self.entries[look.0 as usize].as_ref();
        // Its file may hold another LUT by now, or one at last. That one may even be let go of
        // again: it is loaded once more.
        let lut = grade.and_then(|g| g.lut.as_deref());
        let has_lut = |a: &Appearance| {
            lut.is_none_or(|path| {
                let now = luts.peek(path);
                now.is_some_and(|now| same_lut(a.grade.lut.as_ref().map(|l| &l.lut), now.as_ref()))
            })
        };
        entry.is_some_and(|a| a.source == source && a.rev == rev && has_lut(a))
    }

    /// `settings` turns a grade into settings, or says `None` to keep the look the clip has.
    fn update(
        &mut self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        before: Option<(&Program, &LookTable)>,
        luts: &LutCache,
        mut settings: impl FnMut(&GradeParams) -> Option<GradeSettings>,
    ) -> bool {
        if slot.program != self.program || program.id() != self.program {
            return false;
        }
        let mut changed = false;
        for (clip, look, source) in files(slot, sources) {
            let Some((grade, rev)) = program.grade(look) else {
                continue;
            };
            if self.is_current(look, source.id, (grade, rev), luts) {
                continue;
            }
            let ix = look.0 as usize;
            let grade = match grade.map(&mut settings) {
                None => GradeSettings::default(),
                Some(Some(settings)) => settings,
                Some(None) => {
                    let on_source = |a: &Arc<Appearance>| a.source == source.id;
                    if !self.entries[ix].as_ref().is_some_and(on_source) {
                        self.entries[ix] = before.and_then(|(program, looks)| {
                            let look = program.look_of(clip)?;
                            let entry = looks.entries.get(look.0 as usize)?;
                            entry.clone().filter(on_source)
                        });
                        changed |= self.entries[ix].is_some();
                    }
                    continue;
                }
            };
            let lut_id = grade.lut.as_ref().map(|l| self.lut_id(&l.lut));
            self.entries[ix] = Some(Arc::new(Appearance {
                rev,
                source: source.id,
                color: source.resolved.color.clone(),
                grade,
                lut_id,
            }));
            changed = true;
        }
        changed
    }

    /// Replaces the grade of `look`, keeping its source and color (a grade being dragged).
    /// Without an appearance yet, nothing happens.
    pub(crate) fn regrade(&mut self, look: LookIx, grade: GradeSettings) {
        let lut_id = grade.lut.as_ref().map(|l| self.lut_id(&l.lut));
        if let Some(Some(entry)) = self.entries.get_mut(look.0 as usize) {
            *entry = Arc::new(Appearance {
                rev: next_rev(),
                source: entry.source,
                color: entry.color.clone(),
                grade,
                lut_id,
            });
        }
    }

    /// Every look without its grade: the source's colors only.
    pub(crate) fn ungraded(&self) -> LookTable {
        let mut table = self.clone();
        for i in 0..table.entries.len() {
            table.regrade(LookIx(i as u32), GradeSettings::default());
        }
        table
    }

    /// Takes `look` from `other`, a table of the same program.
    pub(crate) fn copy_from(&mut self, look: LookIx, other: &LookTable) {
        if other.program == self.program
            && let Some(Some(a)) = other.entries.get(look.0 as usize)
            && let Some(entry) = self.entries.get_mut(look.0 as usize)
        {
            *entry = Some(Arc::clone(a));
        }
    }

    /// Uses the IDs `other` gave LUTs this table hasn't seen, so a backend doesn't upload the
    /// same LUT again.
    pub(crate) fn know_luts_of(&mut self, other: &LookTable) {
        for (lut, id) in &other.luts {
            if lut.strong_count() > 0 && !self.luts.iter().any(|(l, _)| l.ptr_eq(lut)) {
                self.luts.push((lut.clone(), *id));
            }
        }
    }

    fn lut_id(&mut self, lut: &Arc<Lut3d>) -> LutId {
        let weak = Arc::downgrade(lut);
        if let Some((_, id)) = self.luts.iter().find(|(l, _)| l.ptr_eq(&weak)) {
            return *id;
        }
        // Independent tables and forks of the same snapshot can feed one backend cache.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = LutId(NEXT.fetch_add(1, Ordering::Relaxed));
        self.luts.push((weak, id));
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forked_tables_share_known_luts_but_cannot_alias_new_ones() {
        let lut = Arc::new(Lut3d::identity(2).unwrap());
        let mut a = LookTable::default();
        let id = a.lut_id(&lut);
        let mut b = a.clone();
        assert_eq!(b.lut_id(&lut), id);
        assert_ne!(
            a.lut_id(&Arc::new(Lut3d::identity(3).unwrap())),
            b.lut_id(&Arc::new(Lut3d::identity(4).unwrap()))
        );
        assert_eq!(Arc::strong_count(&lut), 1, "old IDs don't pin LUT data");
    }

    #[test]
    fn a_look_waits_for_the_lut_its_file_holds_now() {
        let grade = GradeParams {
            lut: Some("look.cube".into()),
            ..GradeParams::default()
        };
        let luts = LutCache::default();
        let old = Arc::new(Lut3d::identity(2).unwrap());
        luts.insert("look.cube", Arc::clone(&old));
        let table = LookTable {
            entries: vec![Some(Arc::new(Appearance {
                rev: 1,
                source: SourceId(1),
                color: crate::test_support::color_setup(),
                grade: luts.settings(&grade),
                lut_id: None,
            }))],
            ..LookTable::default()
        };
        let current =
            |luts: &LutCache| table.is_current(LookIx(0), SourceId(1), (Some(&grade), 1), luts);
        assert!(current(&luts));
        luts.insert("look.cube", Arc::new(Lut3d::identity(2).unwrap()));
        assert!(!current(&luts), "replaced");
        // Replaced, and the new one let go of before it was shown.
        assert!(!current(&LutCache::default()));
    }
}
