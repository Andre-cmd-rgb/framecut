//! Whether playback keeps up: the at-risk signal and the preview quality step that follows it.
//!
//! The present thread reports every frame it shows during playback. Playback is **at risk**
//! when, after the queue first filled, a frame is dropped, late or missing at its due time,
//! or the queue ahead of the playhead runs low. It stays at risk until the queue has been
//! healthy for at least [`RECOVER`], so a single bad moment holds for a while and the state never
//! flaps from frame to frame. Expected moments are not trouble: the first frame after a
//! start, seek or restart (due at once), and the queue emptying at the end of the timeline.
//!
//! While at risk the app pauses background work (thumbnails, waveforms, proxy jobs) and leaves a
//! running export only what it can't do without. When the trouble comes back soon after they
//! got it back, they were the cause, and wait twice as long each further time: an export that
//! playback can't stand beside it doesn't make it stumble every few seconds. When the
//! trouble repeats within the same at-risk stretch (a decoder or renderer that can't keep up,
//! rather than one slow moment) the engine also asks the viewer for
//! [`PreviewQuality::Reduced`]. It steps back up after the same healthy stretch, and after
//! twice as long each further time it had to step down while playing, so a picture too heavy
//! at full quality settles at reduced quality rather than stepping up and down every few
//! seconds. The frame rate, the audio clock and export are never touched.
//!
//! When frames are dropped even then, this machine can't play the picture in time however small
//! it is drawn: [`PlaybackHealth::dropping`] says so, so that the app can tell the user.

use std::time::{Duration, Instant};

use fc_render::exact_shape;
use serde::{Deserialize, Serialize};

/// How the viewer renders frames during playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PreviewQuality {
    /// At the viewer's own size.
    #[default]
    Full,
    /// One step down while frames are at risk: about two thirds of the viewer's size and at
    /// most 720 lines (1080p becomes 720p), scaled up for display.
    Reduced,
}

impl PreviewQuality {
    /// The size to render a viewer of `full` size at: itself at full quality; reduced, two
    /// thirds of it and at most 720 lines, keeping its shape: a simple one, like the film's
    /// 16:9, exactly, so that titles break their lines as at full quality.
    pub fn render_size(self, full: (u32, u32)) -> (u32, u32) {
        match self {
            PreviewQuality::Full => full,
            PreviewQuality::Reduced => {
                let (w, h) = (u64::from(full.0.max(1)), u64::from(full.1.max(1)));
                // Two thirds, or 720 lines when that is less: scale = min(2/3, 720/h).
                let (num, den) = if 720 * 3 < h * 2 { (720, h) } else { (2, 3) };
                let scale = |v: u64| ((v * num + den / 2) / den).max(1) as u32;
                let size = (scale(w), scale(h));
                exact_shape(full, size).unwrap_or(size)
            }
        }
    }
}

/// What the status bar shows and what background work follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PlaybackHealth {
    /// Playback frames are at risk: pause background work until this clears.
    pub at_risk: bool,
    /// The quality the viewer renders at now.
    pub quality: PreviewQuality,
    /// Frames are dropped although the preview was stepped down (or should have been, for a
    /// viewer that can't). Clears once none was for [`RECOVER`].
    pub dropping: bool,
}

/// Healthy time needed to leave the at-risk state.
pub const RECOVER: Duration = Duration::from_secs(2);

/// One frame shown during playback.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Shown {
    pub at: Instant,
    /// The first frame after a start, seek or restart: the queue is still filling.
    pub starts_run: bool,
    /// Frames still queued after this one.
    pub queue_depth: usize,
    /// The queue's target length.
    pub capacity: usize,
    pub late_ms: f64,
    pub interval_ms: f64,
    /// Frames not shown right before this one.
    pub dropped: u32,
    /// The last frame of the timeline is decoded: the queue only empties from here.
    pub draining: bool,
}

/// The longest playback must stay healthy before the preview steps back up, or before other
/// work gets its share back.
const MAX_HOLD: Duration = Duration::from_secs(32);

/// Trouble this soon after the risk ended came with the work that went on then: an export takes
/// its threads back with its next frame, and what is queued hides it for a moment.
const SOON: Duration = Duration::from_secs(8);

/// Healthy time needed after `times` attempts that came too early.
fn backed_off(times: u32) -> Duration {
    RECOVER.saturating_mul(1 << times.min(8)).min(MAX_HOLD)
}

#[derive(Debug, Default)]
pub(crate) struct RiskMonitor {
    at_risk: bool,
    last_trouble: Option<Instant>,
    /// The queue filled since the run started, so a low queue now means trouble rather than
    /// preroll.
    primed: bool,
    /// Frames shown since the run started.
    run_frames: usize,
    /// Signs of trouble since playback last became at risk, or since it was healthy for
    /// [`RECOVER`] while the risk is held for longer.
    episode: u32,
    /// When the risk last ended, unless the preview stepped up since: then that is what may
    /// have been too early.
    ended: Option<Instant>,
    /// Times in a row the trouble came back when the risk had ended.
    returns: u32,
    /// The preview is stepped down (see [`RiskMonitor::step_down`]).
    reduced: bool,
    /// Step-downs since playback started. Each doubles how long playback must stay healthy
    /// before stepping back up, so a picture too heavy at full quality settles at reduced
    /// quality instead of stepping up and back down every few seconds.
    step_downs: u32,
    /// The last frame dropped while stepped down, until that is long enough ago.
    last_drop: Option<Instant>,
}

fn low_water(capacity: usize) -> usize {
    (capacity / 4).max(1)
}

fn high_water(capacity: usize) -> usize {
    (capacity / 2).max(1)
}

impl RiskMonitor {
    pub fn at_risk(&self) -> bool {
        self.at_risk
    }

    /// Worth rendering the preview at reduced quality: the trouble repeated within one
    /// at-risk stretch (one slow moment is not enough, since a smaller picture wouldn't have
    /// helped it), and playback hasn't been healthy for long enough since. That takes
    /// [`RECOVER`] after the first step-down and twice as long after each further one, up to
    /// [`MAX_HOLD`].
    pub fn step_down(&self) -> bool {
        self.reduced
    }

    /// Whether stepping down wasn't enough: frames are still dropped.
    pub fn dropping(&self) -> bool {
        self.last_drop.is_some()
    }

    /// Healthy time needed to step back up.
    fn hold(&self) -> Duration {
        backed_off(self.step_downs.saturating_sub(1))
    }

    /// Takes in a shown frame. Returns the new state when it changed.
    pub fn shown(&mut self, f: Shown) -> Option<bool> {
        if f.starts_run {
            self.primed = false;
            self.run_frames = 0;
        }
        self.run_frames += 1;
        // Primed once the queue fills, or after a queue's worth of frames: a decoder that
        // never fills it is itself the trouble.
        if f.queue_depth >= high_water(f.capacity) || self.run_frames > f.capacity {
            self.primed = true;
        }
        if self.reduced && !f.starts_run && f.dropped > 0 {
            self.last_drop = Some(f.at);
        } else if self
            .last_drop
            .is_some_and(|t| f.at.saturating_duration_since(t) >= RECOVER)
        {
            self.last_drop = None;
        }
        let low = !f.draining && f.queue_depth < low_water(f.capacity);
        let trouble = self.primed
            && !f.starts_run
            && (f.dropped > 0 || f.late_ms > f.interval_ms / 2.0 || low);
        if trouble {
            return self.trouble(f.at);
        }
        let healthy = f.draining || f.queue_depth >= high_water(f.capacity);
        let quiet_for = |hold: Duration| {
            self.last_trouble
                .is_none_or(|t| f.at.saturating_duration_since(t) >= hold)
        };
        let mut changed = None;
        if self.at_risk && healthy && quiet_for(RECOVER) {
            self.episode = 0;
            if quiet_for(backed_off(self.returns)) {
                self.at_risk = false;
                self.ended = Some(f.at);
                changed = Some(false);
            }
        }
        if self.reduced && !self.at_risk && healthy && quiet_for(self.hold()) {
            self.reduced = false;
            self.ended = None;
        }
        changed
    }

    /// A frame missed its due time (or another sign of trouble). Returns the new state when
    /// it changed.
    pub fn trouble(&mut self, at: Instant) -> Option<bool> {
        self.last_trouble = Some(at);
        if self.at_risk {
            if self.episode == 0 {
                // Without the others, too: it wasn't them.
                self.returns = 0;
            }
            self.episode = self.episode.saturating_add(1);
            if self.episode >= 2 && !self.reduced {
                self.reduced = true;
                self.step_downs = self.step_downs.saturating_add(1);
            }
            return None;
        }
        self.at_risk = true;
        self.episode = 1;
        if let Some(ended) = self.ended {
            let soon = at.saturating_duration_since(ended) < SOON;
            self.returns = if soon { self.returns + 1 } else { 0 };
        }
        Some(true)
    }

    /// Playback stopped or video is hidden: nothing is at risk. Returns the new state when it
    /// changed.
    pub fn reset(&mut self) -> Option<bool> {
        let was = self.at_risk;
        *self = RiskMonitor::default();
        was.then_some(false)
    }
}

#[cfg(test)]
mod tests {
    use fc_titles::{Template, TitleSpec, layout};

    use super::*;

    const CAPACITY: usize = 18;
    const INTERVAL: f64 = 1000.0 / 60.0;

    struct Run {
        monitor: RiskMonitor,
        start: Instant,
        frame: u32,
    }

    impl Run {
        fn new() -> Run {
            Run {
                monitor: RiskMonitor::default(),
                start: Instant::now(),
                frame: 0,
            }
        }

        /// Shows the next frame at its due time with `depth` queued and `dropped` before it.
        fn show(&mut self, depth: usize, dropped: u32, late_ms: f64) -> Option<bool> {
            let at =
                self.start + Duration::from_secs_f64(f64::from(self.frame) * INTERVAL / 1000.0);
            let starts_run = self.frame == 0;
            self.frame += 1 + dropped;
            self.monitor.shown(Shown {
                at,
                starts_run,
                queue_depth: depth,
                capacity: CAPACITY,
                late_ms,
                interval_ms: INTERVAL,
                dropped,
                draining: false,
            })
        }

        fn healthy(&mut self, frames: u32) -> Vec<bool> {
            (0..frames).filter_map(|_| self.show(17, 0, 0.3)).collect()
        }
    }

    #[test]
    fn preroll_is_not_trouble() {
        let mut r = Run::new();
        // The queue fills from empty after a start; the first frames are a little late.
        for depth in [0, 1, 2, 4, 8, 12, 16, 17] {
            assert_eq!(r.show(depth, 0, 5.0), None);
        }
        assert!(r.healthy(300).is_empty());
        assert!(!r.monitor.at_risk());
    }

    #[test]
    fn a_drop_holds_the_risk_until_the_queue_has_been_healthy_for_a_while() {
        let mut r = Run::new();
        r.healthy(60);
        assert_eq!(r.show(17, 2, 0.3), Some(true));
        assert!(!r.monitor.step_down(), "one slow moment: no quality step");
        // Healthy again at once, but not for long enough.
        let early = r.healthy((RECOVER.as_secs_f64() * 60.0) as u32 - 5);
        assert!(early.is_empty(), "{early:?}");
        assert!(r.monitor.at_risk());
        assert_eq!(r.healthy(10), vec![false]);
        assert!(!r.monitor.at_risk());
    }

    #[test]
    fn repeated_trouble_extends_the_risk_instead_of_flapping() {
        let mut r = Run::new();
        r.healthy(60);
        let mut changes = Vec::new();
        // A bad frame every second for ten seconds.
        for _ in 0..10 {
            changes.extend(r.show(17, 0, 12.0));
            changes.extend(r.healthy(59));
        }
        assert_eq!(changes, vec![true], "entered once, never left in between");
        assert!(r.monitor.step_down(), "repeated trouble steps quality down");
        assert_eq!(r.healthy(200), vec![false]);
        assert!(
            !r.monitor.step_down(),
            "and back up after two quiet seconds"
        );
    }

    #[test]
    fn a_picture_too_heavy_at_full_quality_steps_back_up_less_and_less_often() {
        let mut r = Run::new();
        r.healthy(60);
        // Full quality can't keep up (every tenth frame is late); reduced quality can.
        let (mut ups, mut was) = (Vec::new(), false);
        for i in 0..60 * 60 {
            let late = if !r.monitor.step_down() && i % 10 == 0 {
                12.0
            } else {
                0.3
            };
            r.show(17, 0, late);
            let now = r.monitor.step_down();
            if was && !now {
                ups.push(r.frame);
            }
            was = now;
        }
        // Back up after 2, 4, 8 and 16 s at reduced quality: not every couple of seconds.
        let gaps: Vec<u32> = ups.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(ups.len() <= 5, "stepped up {} times: {ups:?}", ups.len());
        assert!(gaps.windows(2).all(|g| g[1] > g[0] * 3 / 2), "{gaps:?}");
        assert!(was, "settled at reduced quality");
        assert_eq!(r.monitor.returns, 0, "other work isn't made to wait for it");
        // Pausing forgets it: the next run starts at full quality with the short hold.
        r.monitor.reset();
        assert!(!r.monitor.step_down());
        assert_eq!(r.monitor.hold(), RECOVER);
    }

    /// Plays for `seconds` beside an export that has its threads while nothing is at risk: a
    /// frame or `several` are late when it had them for `after` seconds. Returns when playback
    /// became at risk, in seconds.
    fn beside_an_export(r: &mut Run, seconds: u32, after: u32, several: bool) -> Vec<u32> {
        let (mut risks, mut full_for) = (Vec::new(), 0);
        for _ in 0..60 * seconds {
            let hurts = full_for >= 60 * after && !r.monitor.at_risk();
            let again = several && r.monitor.at_risk() && full_for > 0;
            let late = if hurts || again { 12.0 } else { 0.3 };
            // It gives them up with its next frame.
            full_for = if r.monitor.at_risk() { 0 } else { full_for + 1 };
            if r.show(17, 0, late) == Some(true) {
                risks.push(r.frame / 60);
            }
        }
        risks
    }

    #[test]
    fn others_who_come_back_too_early_come_back_later_each_time() {
        for (after, several) in [(1, false), (1, true), (3, false), (3, true)] {
            let mut r = Run::new();
            let risks = beside_an_export(&mut r, 180, after, several);
            let context = format!("{after} s, {several}: {risks:?}");
            assert!((5..=12).contains(&risks.len()), "{context}");
            let last = &risks[risks.len() - 2..];
            assert!(last[1] - last[0] >= 30, "{context}");
            assert!(
                several || !r.monitor.step_down(),
                "one late frame at a time isn't the picture's fault: {context}"
            );
        }
    }

    /// A film with a slow cut every five seconds, whatever else runs: other work gets its turn
    /// in between, and the picture stays as it is.
    #[test]
    fn trouble_that_comes_without_the_others_too_does_not_shut_them_out() {
        let mut r = Run::new();
        let mut held = 0;
        for i in 0..60 * 120 {
            r.show(17, 0, if i % 300 == 299 { 12.0 } else { 0.3 });
            assert!(!r.monitor.step_down());
            held += u32::from(r.monitor.at_risk());
        }
        assert!(held < 60 * 120 * 4 / 5, "{} s of 120", held / 60);
    }

    #[test]
    fn frames_dropped_at_reduced_quality_are_told_until_they_stop() {
        let mut r = Run::new();
        r.healthy(60);
        // The two that step the quality down were dropped at full quality.
        r.show(17, 1, 0.3);
        r.show(17, 1, 0.3);
        assert!(r.monitor.step_down() && !r.monitor.dropping());
        r.healthy(10);
        assert!(!r.monitor.dropping(), "stepping down was enough");
        // It wasn't. One a second is told as one state, not once a second.
        for _ in 0..5 {
            r.show(17, 1, 0.3);
            for _ in 0..58 {
                r.show(17, 0, 0.3);
                assert!(r.monitor.dropping());
            }
        }
        // A late frame is shown all the same.
        r.show(17, 0, 12.0);
        r.healthy(61);
        assert!(!r.monitor.dropping(), "none for two seconds");
        assert!(r.monitor.step_down(), "the late one holds the quality");
        // Pausing ends it at once.
        r.show(17, 1, 0.3);
        assert!(r.monitor.dropping());
        r.monitor.reset();
        assert!(!r.monitor.dropping());
    }

    #[test]
    fn a_draining_queue_is_trouble_and_recovery_needs_it_refilled() {
        let mut r = Run::new();
        r.healthy(60);
        let mut changes = Vec::new();
        // The decoder slows down: the queue drains frame by frame.
        for depth in (0..17).rev() {
            changes.extend(r.show(depth, 0, 0.5));
        }
        assert_eq!(changes, vec![true]);
        // On time again, but the queue stays shallow: still at risk, however long.
        for _ in 0..300 {
            assert_eq!(r.show(5, 0, 0.5), None);
        }
        assert!(r.monitor.at_risk());
        assert_eq!(
            r.healthy(1),
            vec![false],
            "refilled and quiet for long enough"
        );
    }

    #[test]
    fn a_decoder_that_never_fills_the_queue_is_caught_after_preroll() {
        let mut r = Run::new();
        let mut changes = Vec::new();
        for _ in 0..40 {
            changes.extend(r.show(0, 0, 3.0));
        }
        assert_eq!(changes, vec![true]);
    }

    #[test]
    fn reduced_renders_one_step_down_keeping_the_shape() {
        let full = PreviewQuality::Full;
        let reduced = PreviewQuality::Reduced;
        assert_eq!(full.render_size((1920, 1080)), (1920, 1080));
        assert_eq!(reduced.render_size((1920, 1080)), (1280, 720));
        // 853 x 480 isn't quite 16:9.
        assert_eq!(reduced.render_size((1280, 720)), (848, 477));
        assert_eq!(reduced.render_size((1279, 720)), (853, 480));
        // A tall 4K viewer goes down to 720 lines, not just two thirds.
        assert_eq!(reduced.render_size((3840, 2160)), (1280, 720));
        assert_eq!(reduced.render_size((1, 1)), (1, 1));
        assert_eq!(reduced.render_size((0, 0)), (1, 1));
    }

    /// Whether a title's last word still fits on a line can hang on a thousandth of the shape.
    #[test]
    fn titles_break_their_lines_alike_at_reduced_quality() {
        let text = "desert The to Morocco to Amina and";
        let mut title = TitleSpec::new(Template::CenteredTitle, [text]);
        title.lines[0].size = Some(0.097);
        let lines = |(width, height)| {
            let lines = layout(&title, width, height).lines;
            lines.into_iter().map(|l| l.text).collect::<Vec<_>>()
        };
        for units in 20..=240 {
            let full = (units * 16, units * 9);
            let reduced = PreviewQuality::Reduced.render_size(full);
            assert_eq!(lines(reduced), lines(full), "{full:?} at {reduced:?}");
        }
    }

    #[test]
    fn expected_moments_are_not_trouble() {
        let mut r = Run::new();
        r.healthy(60);
        // A restart (an edit under the playhead): its first frame is due at once, so late,
        // possibly after a dropped one.
        r.frame = 0;
        assert_eq!(r.show(17, 1, 16.6), None);
        r.healthy(10);
        // The end of the timeline: the queue empties with nothing left to decode.
        for depth in (0..17).rev() {
            let at = r.start + Duration::from_secs_f64(f64::from(r.frame) * INTERVAL / 1000.0);
            r.frame += 1;
            let shown = Shown {
                at,
                starts_run: false,
                queue_depth: depth,
                capacity: CAPACITY,
                late_ms: 0.3,
                interval_ms: INTERVAL,
                dropped: 0,
                draining: true,
            };
            assert_eq!(r.monitor.shown(shown), None);
        }
        assert!(!r.monitor.at_risk());
    }

    #[test]
    fn missed_frames_and_resets() {
        let mut r = Run::new();
        r.healthy(30);
        assert_eq!(r.monitor.trouble(r.start), Some(true));
        assert_eq!(r.monitor.trouble(r.start), None);
        assert_eq!(r.monitor.reset(), Some(false));
        assert_eq!(r.monitor.reset(), None);
    }
}
