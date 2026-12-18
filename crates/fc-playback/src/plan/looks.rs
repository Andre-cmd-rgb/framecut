//! Look slots: each file clip's grade applied to the source it plays from.

use std::sync::Arc;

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

/// The appearances of a program's look slots, built as slots first need them (loading LUTs
/// through the [`LutCache`]), on the decode or render worker. Two appearances with equal
/// [`Appearance::rev`] and [`Appearance::source`] grade identically.
#[derive(Debug, Clone, Default)]
pub struct LookTable {
    program: ProgramId,
    entries: Vec<Option<Appearance>>,
    luts: Vec<(Arc<Lut3d>, LutId)>,
    next_lut: u64,
}

impl LookTable {
    /// An empty table for `program`. LUT IDs carry over from `previous`, so a backend keeps
    /// its uploaded LUTs across an edit.
    pub fn new(program: &Program, previous: Option<&LookTable>) -> LookTable {
        LookTable {
            program: program.id(),
            entries: vec![None; program.looks()],
            luts: previous.map(|p| p.luts.clone()).unwrap_or_default(),
            next_lut: previous.map_or(1, |p| p.next_lut),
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
        if let Some((_, id)) = self.luts.iter().find(|(l, _)| Arc::ptr_eq(l, lut)) {
            return *id;
        }
        let id = LutId(self.next_lut);
        self.next_lut += 1;
        self.luts.push((Arc::clone(lut), id));
        id
    }
}
