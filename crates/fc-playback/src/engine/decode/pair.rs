//! Decoding the sides of a pair ([`crate::engine::pair`]).

use std::sync::Arc;

use super::{Decoder, Timeline};
use crate::engine::pair::{PairJob, PairSide};
use crate::plan::{Evaluator, Horizon, Program, SlotReport};

impl Decoder<'_> {
    /// Decodes one side and hands it to the present thread, like a still: with the same
    /// decoders, history and looks. Publishes nothing once the pair is over.
    pub(super) fn pair_side(
        &mut self,
        job: PairJob,
        timeline: &Timeline,
        program: &Arc<Program>,
        eval: &mut Evaluator<'_>,
        horizon: &mut Horizon,
    ) {
        self.enter_run(job.run, job.index, program, horizon);
        let mut slot = self.take_slot(program);
        let s = Arc::make_mut(&mut slot);
        eval.evaluate_into(job.index, job.run, s);
        // Its titles rasterize while its pictures decode.
        if s.titles().next().is_some()
            && let Some(target) = self.sink.pair_target(self.shared.config.output)
        {
            for title in s.titles() {
                self.titles
                    .request(program, title, target.width, target.height);
            }
        }
        let mut outcome = self.resolve(s, &*timeline.resolver, &job.control);
        if outcome.is_ok() {
            for held in job.held.iter().flatten() {
                s.adopt(held);
            }
            outcome = self.decode(s, &job.control, &mut SlotReport::default());
        }
        // A decoder that failed with its device says nothing about the file.
        let lost = match (&s.error, &self.gpu) {
            (Some(_), Some(gpu)) => gpu.lost(),
            _ => None,
        };
        if lost.is_none() && outcome.is_ok() {
            outcome = self.wait_for_looks(program, s, &job.control);
        }
        drop(job.held);
        self.slots.push(Arc::clone(&slot));
        #[cfg(test)]
        self.shared.before_publish();
        // Frames nobody will see are released outside the lock.
        let _unseen = {
            let mut st = self.shared.lock();
            // Under the lock: whatever ended the pair a moment ago cancelled this.
            let over =
                outcome.is_err() || lost.is_some() || job.control.is_cancelled() || st.shutdown;
            match (&mut st.pair, &self.stage) {
                (Some(pair), Some(stage)) if !over => {
                    let side = PairSide {
                        slot,
                        stage: stage.clone(),
                    };
                    let before = pair.sides[job.side].replace(side);
                    pair.fresh = true;
                    st.stage.clone_from(&self.stage);
                    self.shared.present_cv.notify_all();
                    before.map(|side| side.slot)
                }
                _ => Some(slot),
            }
        };
        if let Some(loss) = lost {
            let sink = Arc::clone(&self.sink);
            self.shared
                .device_failed(&sink, self.device, &loss.to_string());
            // The sink may not know yet.
            self.shared.lock().want_device(self.shared);
        }
    }
}
