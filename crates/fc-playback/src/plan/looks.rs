//! Look slots: each file clip's grade applied to the source it plays from.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use fc_color::Lut3d;
use fc_render::{ColorSetup, GradeSettings};

use super::program::next_rev;
use super::{Input, LookIx, Program, ProgramId, Slot, SourceId, Sources};
use crate::grade::{GradeParams, LutCache};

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
        self.update(slot, program, sources, None, luts, |grade, _| {
            Some(luts.settings(grade))
        })
    }

    /// As [`LookTable::prepare`], for playback: a grade whose LUT isn't loaded yet doesn't hold
    /// up a clip that already has a look on the same source, in this table or (just after an
    /// edit) in `before`'s program. The clip keeps that look and `loading` gets the file; call
    /// again once it is loaded. A clip without a look yet waits here for its LUT, rather than
    /// showing ungraded first.
    pub(crate) fn prepare_live(
        &mut self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        before: Option<(&Program, &LookTable)>,
        luts: &LutCache,
        loading: &mut Vec<PathBuf>,
    ) -> bool {
        self.update(slot, program, sources, before, luts, |grade, has_look| {
            let settings = luts.try_settings(grade);
            if settings.is_some() || !has_look {
                return Some(settings.unwrap_or_else(|| luts.settings(grade)));
            }
            if let Some(path) = &grade.lut
                && !loading.contains(path)
            {
                loading.push(path.clone());
            }
            None
        })
    }

    /// `settings` turns a grade into settings, or says `None` to keep the look the clip has
    /// (told by its second argument).
    fn update(
        &mut self,
        slot: &Slot,
        program: &Program,
        sources: &Sources,
        before: Option<(&Program, &LookTable)>,
        luts: &LutCache,
        mut settings: impl FnMut(&GradeParams, bool) -> Option<GradeSettings>,
    ) -> bool {
        if slot.program != self.program || program.id() != self.program {
            return false;
        }
        let mut changed = false;
        for side in slot.layers.iter().flat_map(|l| l.sides()) {
            let Input::File { picture, look, .. } = side.input else {
                continue;
            };
            let Some(source) = slot
                .requests
                .get(usize::from(picture.0))
                .and_then(|r| r.source)
                .and_then(|id| sources.get(id))
            else {
                continue;
            };
            let Some((grade, rev)) = program.grade(look) else {
                continue;
            };
            let ix = look.0 as usize;
            let on_source = |a: &Arc<Appearance>| a.source == source.id;
            let own = self.entries[ix].clone().filter(on_source);
            // Made while its LUT couldn't be read, which is there now.
            let lut = grade.and_then(|g| g.lut.as_deref());
            let lacks_lut = |a: &Appearance| {
                a.grade.lut.is_none()
                    && lut.is_some_and(|path| matches!(luts.peek(path), Some(Some(_))))
            };
            if own.as_ref().is_some_and(|a| a.rev == rev && !lacks_lut(a)) {
                continue;
            }
            let grade = match grade {
                None => GradeSettings::default(),
                Some(grade) => {
                    let look = own.or_else(|| {
                        let (program, looks) = before?;
                        let look = program.look_of(side.clip)?;
                        let entry = looks.entries.get(look.0 as usize)?;
                        entry.clone().filter(on_source)
                    });
                    match settings(grade, look.is_some()) {
                        Some(settings) => settings,
                        None => {
                            changed |= self.entries[ix].is_none();
                            self.entries[ix] = look;
                            continue;
                        }
                    }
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
}
