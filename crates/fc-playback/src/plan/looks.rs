//! Look slots: each file clip's grade applied to the source it plays from.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use fc_color::Lut3d;
use fc_render::{ColorSetup, GradeSettings};

use super::{Input, LookIx, Program, ProgramId, Slot, SourceId, Sources};
use crate::grade::LutCache;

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
        self.source == other.source
            && self.lut_id == other.lut_id
            && (self.rev == other.rev
                || (a.exposure_stops == b.exposure_stops
                    && a.temperature == b.temperature
                    && a.tint == b.tint
                    && a.look == b.look
                    && a.lut.as_ref().map(|l| (l.input, l.strength))
                        == b.lut.as_ref().map(|l| (l.input, l.strength))))
    }
}

/// The appearances of a program's look slots, built as slots first need them (loading LUTs
/// through the [`LutCache`]), on the decode or render worker.
#[derive(Debug, Clone, Default)]
pub struct LookTable {
    program: ProgramId,
    entries: Vec<Option<Appearance>>,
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
        self.entries.get(look.0 as usize)?.as_ref()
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
            let current = self.entries[look.0 as usize]
                .as_ref()
                .is_some_and(|a| a.rev == rev && a.source == source.id);
            if current {
                continue;
            }
            let grade = grade.map(|g| luts.settings(g)).unwrap_or_default();
            let lut_id = grade.lut.as_ref().map(|l| self.lut_id(&l.lut));
            self.entries[look.0 as usize] = Some(Appearance {
                rev,
                source: source.id,
                color: source.resolved.color.clone(),
                grade,
                lut_id,
            });
            changed = true;
        }
        changed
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
