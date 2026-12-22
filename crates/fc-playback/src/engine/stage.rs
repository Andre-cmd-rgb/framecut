//! How the engine binds looks to a frame right before it is drawn.
//!
//! The decode thread publishes a [`Stage`]: the program its frames belong to and the looks
//! they need, LUTs loaded. A grade being dragged, or grades switched off to compare, live apart
//! in [`Grades`], a mailbox that holds only the latest values. The present thread puts the
//! newest of both together ([`Overlay::table`]), so a grade reaches the next frame shown
//! without touching anything decoded.

use std::path::PathBuf;
use std::sync::Arc;

use fc_core::ClipId;

use crate::grade::{GradeParams, LutCache};
use crate::plan::{LookTable, Program};

/// A program and its looks, as one snapshot. Every queued frame belongs to the newest one.
#[derive(Debug, Clone)]
pub(super) struct Stage {
    /// `State::timeline_gen` of the timeline it was compiled from.
    pub timeline: u64,
    pub program: Arc<Program>,
    pub looks: Arc<LookTable>,
}

/// A clip's grade shown instead of the one saved in the timeline.
#[derive(Debug, Clone, PartialEq)]
struct LiveGrade {
    clip: ClipId,
    grade: GradeParams,
    /// Ends with the stage of this timeline: the one that carries the committed grade, or the
    /// current one when the preview was cancelled. `None` while it goes on.
    until: Option<u64>,
}

impl LiveGrade {
    fn shows_on(&self, timeline: u64) -> bool {
        self.until.is_none_or(|end| timeline < end)
    }
}

/// The latest grades asked for on top of the timeline's.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Grades {
    /// Shows every clip without its grade.
    pub bypass: bool,
    live: Vec<LiveGrade>,
}

impl Grades {
    /// With `grades` as the ones being previewed. Ones that wait for their commit to arrive
    /// stay, unless `grades` has the clip again. `timeline` is the newest stage's.
    pub fn preview(&self, grades: &[(ClipId, GradeParams)], timeline: Option<u64>) -> Grades {
        let mut live: Vec<LiveGrade> = self
            .live
            .iter()
            .filter(|l| {
                l.until.is_some()
                    && timeline.is_none_or(|t| l.shows_on(t))
                    && !grades.iter().any(|(clip, _)| *clip == l.clip)
            })
            .cloned()
            .collect();
        live.extend(grades.iter().map(|(clip, grade)| LiveGrade {
            clip: *clip,
            grade: grade.clone(),
            until: None,
        }));
        Grades { live, ..*self }
    }

    /// Ends the previews going on once the stage of `timeline` is there.
    pub fn end(&self, timeline: u64) -> Grades {
        let mut ended = self.clone();
        for l in &mut ended.live {
            l.until.get_or_insert(timeline);
        }
        ended
    }

    /// Only the choice to compare: for another timeline altogether.
    pub fn without_previews(&self) -> Grades {
        Grades {
            live: Vec::new(),
            ..*self
        }
    }

    fn change(&self, stage: &Stage) -> bool {
        self.bypass || self.live.iter().any(|l| l.shows_on(stage.timeline))
    }
}

/// The looks frames are drawn with now, made again only when something in them changed.
#[derive(Debug, Default)]
pub(super) struct Overlay {
    last: Option<Applied>,
}

#[derive(Debug)]
struct Applied {
    base: Arc<LookTable>,
    grades: Arc<Grades>,
    luts_loaded: u64,
    table: Arc<LookTable>,
}

impl Overlay {
    /// `stage`'s looks with `grades` applied. A grade whose LUT isn't loaded yet leaves the
    /// clip as it was shown last and names the file in `missing`; `luts_loaded` moves when one
    /// has loaded.
    pub fn table(
        &mut self,
        stage: &Stage,
        grades: &Arc<Grades>,
        luts: &LutCache,
        luts_loaded: u64,
        missing: &mut Vec<PathBuf>,
    ) -> Arc<LookTable> {
        if !grades.change(stage) {
            self.last = None;
            return Arc::clone(&stage.looks);
        }
        if let Some(l) = &self.last
            && Arc::ptr_eq(&l.base, &stage.looks)
            && Arc::ptr_eq(&l.grades, grades)
            && l.luts_loaded == luts_loaded
        {
            return Arc::clone(&l.table);
        }
        let mut table = if grades.bypass {
            stage.looks.ungraded()
        } else {
            (*stage.looks).clone()
        };
        let last = self.last.as_ref().map(|l| &*l.table);
        if let Some(last) = last {
            table.know_luts_of(last);
        }
        let live = grades.live.iter().filter(|l| l.shows_on(stage.timeline));
        for l in live.filter(|_| !grades.bypass) {
            let Some(look) = stage.program.look_of(l.clip) else {
                continue;
            };
            match luts.try_settings(&l.grade) {
                Some(settings) => table.regrade(look, settings),
                None => {
                    missing.extend(l.grade.lut.clone());
                    if let Some(last) = last {
                        table.copy_from(look, last);
                    }
                }
            }
        }
        let table = Arc::new(table);
        self.last = Some(Applied {
            base: Arc::clone(&stage.looks),
            grades: Arc::clone(grades),
            luts_loaded,
            table: Arc::clone(&table),
        });
        table
    }

    pub fn clear(&mut self) {
        self.last = None;
    }
}
