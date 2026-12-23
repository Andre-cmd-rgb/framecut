//! Drawing the sides of a pair ([`crate::engine::pair`]).

use std::sync::{Arc, MutexGuard};

use super::{MAX_BINDS, Overlay, Screen, Showing, State, View, wait};
use crate::engine::pair::PairSide;
use crate::plan::{Target, TitleHolder, bind};
use crate::sink::SinkError;

/// What the sink shows of a pair.
#[derive(Default)]
pub(super) struct Halves {
    halves: [Half; 2],
    /// The run of the pair: each has its own.
    run: Option<u64>,
    /// The halves' target, until the sink says that it changed.
    target: Option<Target>,
    target_gen: u64,
    /// The pair is on screen, as far as it is there.
    up: bool,
    /// A draw of this pair failed, and was logged.
    failed: bool,
}

#[derive(Default)]
struct Half {
    overlay: Overlay,
    showing: Option<Showing>,
    /// It was on screen when the target changed, and must be drawn again for the new one.
    returns: bool,
}

/// Who keeps the titles of each side.
const HOLDERS: [TitleHolder; 2] = [TitleHolder::Left, TitleHolder::Right];

impl Halves {
    /// Whether it may hold something of a pair.
    pub fn in_use(&self) -> bool {
        self.run.is_some()
    }

    /// Whatever is on screen, the next draw is one, for the target then.
    fn invalidate(&mut self) {
        self.target = None;
        for half in &mut self.halves {
            half.returns |= half.showing.take().is_some();
        }
        self.up = false;
    }
}

/// One step while a pair is shown: draws the sides there are if something about them changed,
/// or waits.
pub(super) fn step(screen: &mut Screen<'_>, mut st: MutexGuard<'_, State>, view: &View) {
    let run = st.run;
    if screen.pair.run != Some(run) {
        // What the one before held goes first: its surfaces are the decoders'.
        drop(st);
        screen.pair = Halves {
            run: Some(run),
            ..Halves::default()
        };
        screen.let_go();
        return;
    }
    let redraw = std::mem::take(&mut st.redraw);
    let fresh = st
        .pair
        .as_mut()
        .is_some_and(|p| std::mem::take(&mut p.fresh));
    if !redraw && !fresh {
        wait(screen.shared, st, None);
        return;
    }
    let mut sides = st
        .pair
        .as_ref()
        .map(|p| p.sides.clone())
        .unwrap_or_default();
    drop(st);
    for side in sides.iter_mut().flatten() {
        // Its looks may have changed since the side was decoded (a LUT arrived).
        if side.stage.program.id() == view.stage.program.id() {
            side.stage = view.stage.clone();
        }
    }
    screen.draw_pair(sides, view);
    screen.let_go();
}

impl Screen<'_> {
    /// Draws the two halves, unless they are on screen already. A side that isn't there yet
    /// leaves its half empty; one whose title isn't rasterized yet stays as it was. Whatever is
    /// missing wakes this thread when it comes.
    fn draw_pair(&mut self, sides: [Option<PairSide>; 2], view: &View) {
        let shared = self.shared;
        let output = shared.config.output;
        if self.pair.target_gen != view.target_gen {
            self.pair.invalidate();
            self.pair.target_gen = view.target_gen;
        }
        for _ in 0..MAX_BINDS {
            let Some(target) = self.pair.target.or_else(|| view.sink.pair_target(output)) else {
                return;
            };
            self.pair.target = Some(target);
            if target.device != view.device {
                // The sink moved to another device a moment ago: that ends the pair.
                self.pair.invalidate();
                shared.target_changed();
                return;
            }
            let mut changed = !self.pair.up;
            // For another target, the halves that were on screen come together.
            let mut waits = false;
            for ((half, side), holder) in (self.pair.halves.iter_mut()).zip(&sides).zip(HOLDERS) {
                let Some(PairSide { slot, stage }) = side else {
                    continue;
                };
                let mut missing = Vec::new();
                let looks = half.overlay.table(
                    stage,
                    &view.grades,
                    &shared.luts,
                    view.luts_loaded,
                    &mut missing,
                );
                for lut in missing {
                    shared.opener.load_lut(lut);
                }
                let ids: Vec<_> = slot.titles().collect();
                let size = (target.width, target.height);
                let titles =
                    (self.titles).bind_titles(holder, &stage.program, &ids, size.0, size.1);
                if !titles.cover(slot) {
                    waits |= half.returns;
                    continue;
                }
                let titles = Arc::new(titles);
                let plan = bind(slot, &looks, &titles, target);
                changed |= !half.showing.as_ref().is_some_and(|s| {
                    plan.same_composition(&bind(&s.slot, &s.looks, &s.titles, s.target))
                });
                half.returns = false;
                half.showing = Some(Showing {
                    slot: Arc::clone(slot),
                    looks,
                    titles,
                    target,
                });
            }
            let plans = (self.pair.halves).each_ref().map(|h| {
                let s = h.showing.as_ref()?;
                Some(bind(&s.slot, &s.looks, &s.titles, s.target))
            });
            if !changed || waits || plans.iter().all(Option::is_none) {
                return;
            }
            let result = view.sink.show_pair(plans.each_ref().map(Option::as_ref));
            match result {
                Ok(_) => {
                    self.pair.up = true;
                    // The single picture isn't on screen any more.
                    self.showing = None;
                    return;
                }
                Err(SinkError::TargetChanged) => self.pair.invalidate(),
                Err(SinkError::DeviceLost(reason)) => {
                    self.pair.invalidate();
                    self.invalidate();
                    shared.device_failed(&view.sink, target.device, &reason);
                    return;
                }
                Err(SinkError::Failed(reason)) => {
                    // The picture before stays up. Once per pair, not for every move of a drag.
                    if !std::mem::replace(&mut self.pair.failed, true) {
                        log::warn!("cannot show two frames side by side: {reason}");
                    }
                    self.pair.invalidate();
                    return;
                }
            }
        }
    }

    /// The pair is over: nothing of it is kept.
    pub(super) fn leave_pair(&mut self) {
        self.pair = Halves::default();
        for holder in HOLDERS {
            self.titles.release(holder);
        }
        self.let_go();
    }
}
