//! Mapping between timeline time and screen pixels, zoom and snapping.
//!
//! Pixels are display positions only. Any time that comes back from a pixel position (a click,
//! a drag) is first turned into a whole frame index of the sequence and then into an exact
//! [`Time`] with [`FrameRate::time_of_frame`], so edits always land on the frame grid.

use fc_core::{FrameRate, Rounding, Time};

/// Narrowest zoom: a frame is 1/50 px wide (about 10 minutes of 24 fps on 300 px).
pub const MIN_PX_PER_FRAME: f64 = 0.02;
/// Widest zoom: a frame is 60 px wide.
pub const MAX_PX_PER_FRAME: f64 = 60.0;

/// The visible part of a timeline: frame rate, zoom and horizontal scroll.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimeScale {
    pub rate: FrameRate,
    /// Width of one frame in logical pixels.
    pub px_per_frame: f64,
    /// Frame position (may be fractional) at the left edge.
    pub scroll_frames: f64,
}

impl TimeScale {
    pub fn new(rate: FrameRate) -> TimeScale {
        TimeScale {
            rate,
            px_per_frame: 4.0,
            scroll_frames: 0.0,
        }
    }

    /// `time` in (fractional) frames. Display only.
    pub fn frames_f64(&self, time: Time) -> f64 {
        (time.seconds() * self.rate.as_rational()).to_f64()
    }

    /// X position of `time`, relative to the left edge of the track area.
    pub fn x_of(&self, time: Time) -> f64 {
        (self.frames_f64(time) - self.scroll_frames) * self.px_per_frame
    }

    /// Width of a duration in pixels.
    pub fn width_of(&self, duration: Time) -> f64 {
        self.frames_f64(duration) * self.px_per_frame
    }

    /// Frame index at `x`, rounded as asked. `Down` picks the frame whose cell contains `x`
    /// (playhead clicks); `Nearest` picks the closest frame boundary (edit points).
    pub fn frame_at_x(&self, x: f64, rounding: Rounding) -> i64 {
        let f = x / self.px_per_frame + self.scroll_frames;
        let f = match rounding {
            Rounding::Down => f.floor(),
            Rounding::Up => f.ceil(),
            Rounding::Nearest => f.round(),
        };
        f.clamp(i64::MIN as f64 / 2.0, i64::MAX as f64 / 2.0) as i64
    }

    /// Exact time of the frame at `x`, never before zero.
    pub fn time_at_x(&self, x: f64, rounding: Rounding) -> Time {
        self.rate.time_of_frame(self.frame_at_x(x, rounding).max(0))
    }

    /// A pixel offset as a whole number of frames, for drags (rounded to nearest).
    pub fn frames_for_dx(&self, dx: f64) -> i64 {
        (dx / self.px_per_frame).round() as i64
    }

    /// Multiplies the zoom by `factor`, keeping the time under `anchor_x` in place.
    pub fn zoom_around(&mut self, factor: f64, anchor_x: f64) {
        let anchor_frame = anchor_x / self.px_per_frame + self.scroll_frames;
        self.px_per_frame = (self.px_per_frame * factor).clamp(MIN_PX_PER_FRAME, MAX_PX_PER_FRAME);
        self.scroll_frames = (anchor_frame - anchor_x / self.px_per_frame).max(0.0);
    }

    /// Scrolls by `dx` pixels (positive shows later material). Never before zero.
    pub fn scroll_by_px(&mut self, dx: f64) {
        self.scroll_frames = (self.scroll_frames + dx / self.px_per_frame).max(0.0);
    }

    /// Fits `duration` (plus a small margin) into `width` pixels and scrolls to the start.
    pub fn fit(&mut self, duration: Time, width: f64) {
        let frames = self.frames_f64(duration).max(self.rate.as_f64() * 5.0);
        self.px_per_frame = (width / (frames * 1.05)).clamp(MIN_PX_PER_FRAME, MAX_PX_PER_FRAME);
        self.scroll_frames = 0.0;
    }

    /// Scrolls the least needed so `time` is inside `0..width` with a margin.
    pub fn reveal(&mut self, time: Time, width: f64) {
        let margin = (width * 0.1).min(80.0);
        let x = self.x_of(time);
        if x < margin {
            self.scroll_by_px(x - margin);
        } else if x > width - margin {
            self.scroll_by_px(x - (width - margin));
        }
    }

    /// Frames between ruler labels and between minor ticks, chosen so labels are at least
    /// `min_label_px` apart. Steps are whole frames, then whole seconds and minutes.
    pub fn ruler_steps(&self, min_label_px: f64) -> (i64, i64) {
        let fps = crate::timecode::nominal_fps(self.rate);
        let candidates = [
            (1, 1),
            (2, 1),
            (5, 1),
            (10, 1),
            (fps / 2, 1),
            (fps, fps / 4),
            (2 * fps, fps / 2),
            (5 * fps, fps),
            (10 * fps, fps),
            (15 * fps, 5 * fps),
            (30 * fps, 5 * fps),
            (60 * fps, 10 * fps),
            (120 * fps, 30 * fps),
            (300 * fps, 60 * fps),
            (600 * fps, 60 * fps),
            (1800 * fps, 300 * fps),
            (3600 * fps, 600 * fps),
        ];
        for (major, minor) in candidates {
            if major > 0 && major as f64 * self.px_per_frame >= min_label_px {
                return (major, minor.max(1));
            }
        }
        (3600 * fps, 600 * fps)
    }
}

/// Moves `candidate` onto the closest of `targets` when one is within `threshold`; returns the
/// result and whether it snapped. Ties go to the earlier target.
pub fn snap_to(candidate: Time, targets: &[Time], threshold: Time) -> (Time, bool) {
    let mut best: Option<(Time, Time)> = None;
    for &t in targets {
        let dist = if t > candidate {
            t - candidate
        } else {
            candidate - t
        };
        if dist <= threshold && best.is_none_or(|(_, d)| dist < d) {
            best = Some((t, dist));
        }
    }
    match best {
        Some((t, _)) => (t, true),
        None => (candidate, false),
    }
}

/// Snaps a dragged range `start..start + len` so either end meets a target. Returns the new
/// start. The end that needs the smaller move wins.
pub fn snap_range(start: Time, len: Time, targets: &[Time], threshold: Time) -> Time {
    let (s, s_hit) = snap_to(start, targets, threshold);
    let end = start + len;
    let (e, e_hit) = snap_to(end, targets, threshold);
    let ds = if s > start { s - start } else { start - s };
    let de = if e > end { e - end } else { end - e };
    match (s_hit, e_hit) {
        (true, true) if de < ds => e - len,
        (true, _) => s,
        (false, true) => e - len,
        (false, false) => start,
    }
}

/// `time` rounded to the frame grid.
pub fn snap_to_frame(time: Time, rate: FrameRate, rounding: Rounding) -> Time {
    rate.time_of_frame(rate.frame_at(time, rounding))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::Rational;

    fn secs(s: i64) -> Time {
        Time::from_secs_int(s)
    }

    #[test]
    fn pixel_time_round_trip_is_frame_exact() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        s.px_per_frame = 2.0;
        assert_eq!(s.x_of(secs(1)), 48.0);
        assert_eq!(s.time_at_x(48.0, Rounding::Down), secs(1));
        // 49 px is inside frame 24 (48..50 px).
        assert_eq!(s.frame_at_x(49.0, Rounding::Down), 24);
        assert_eq!(s.frame_at_x(49.2, Rounding::Nearest), 25);
        // Negative positions clamp to zero.
        assert_eq!(s.time_at_x(-30.0, Rounding::Down), Time::ZERO);
        s.scroll_frames = 240.0;
        assert_eq!(s.x_of(secs(10)), 0.0);
        assert_eq!(s.time_at_x(0.0, Rounding::Down), secs(10));
    }

    #[test]
    fn ntsc_frames_are_exact() {
        let s = TimeScale {
            rate: FrameRate::new(24000, 1001),
            px_per_frame: 1.0,
            scroll_frames: 0.0,
        };
        let t = s.time_at_x(24000.0, Rounding::Down);
        assert_eq!(t, secs(1001));
        assert_eq!(t.seconds(), Rational::from_int(1001));
    }

    #[test]
    fn zoom_keeps_anchor_in_place() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        s.px_per_frame = 2.0;
        s.scroll_frames = 100.0;
        let anchor_x = 300.0;
        let before = anchor_x / s.px_per_frame + s.scroll_frames;
        s.zoom_around(2.0, anchor_x);
        assert_eq!(s.px_per_frame, 4.0);
        let after = anchor_x / s.px_per_frame + s.scroll_frames;
        assert!((before - after).abs() < 1e-9);
        s.zoom_around(1e9, 0.0);
        assert_eq!(s.px_per_frame, MAX_PX_PER_FRAME);
        s.zoom_around(1e-12, 0.0);
        assert_eq!(s.px_per_frame, MIN_PX_PER_FRAME);
    }

    #[test]
    fn scroll_and_reveal() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        s.px_per_frame = 1.0;
        s.scroll_by_px(-50.0);
        assert_eq!(s.scroll_frames, 0.0);
        s.reveal(secs(100), 1000.0);
        let x = s.x_of(secs(100));
        assert!((0.0..=1000.0).contains(&x));
        s.fit(secs(60), 1440.0);
        assert!(s.x_of(secs(60)) <= 1440.0);
        assert_eq!(s.scroll_frames, 0.0);
    }

    #[test]
    fn ruler_steps_keep_labels_apart() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        for ppf in [0.02, 0.1, 0.5, 1.0, 4.0, 20.0, 60.0] {
            s.px_per_frame = ppf;
            let (major, minor) = s.ruler_steps(70.0);
            assert!(major as f64 * ppf >= 70.0 || major == 3600 * 24, "{ppf}");
            assert!(minor >= 1 && major % minor == 0, "{ppf}: {major}/{minor}");
        }
        s.px_per_frame = 60.0;
        assert_eq!(s.ruler_steps(70.0).0, 2);
    }

    #[test]
    fn snapping() {
        let targets = [secs(0), secs(10), secs(20)];
        let th = Time::from_seconds(Rational::new(1, 2));
        let near = Time::from_seconds(Rational::new(41, 4)); // 10.25
        assert_eq!(snap_to(near, &targets, th), (secs(10), true));
        assert_eq!(snap_to(secs(15), &targets, th), (secs(15), false));
        // Range 8.75..18.75 at length 10: the start is 1.25 from 10, the end 1.25 from 20.
        // With a 1.5 s threshold, both hit at equal distance and the start wins.
        let th = Time::from_seconds(Rational::new(3, 2));
        let start = Time::from_seconds(Rational::new(35, 4));
        assert_eq!(snap_range(start, secs(10), &targets, th), secs(10));
        let start = Time::from_seconds(Rational::new(95, 10));
        let len = Time::from_seconds(Rational::new(103, 10));
        // Start 9.5 is 0.5 from 10; end 19.8 is 0.2 from 20: the end wins.
        assert_eq!(snap_range(start, len, &targets, th), secs(20) - len);
        assert_eq!(
            snap_to_frame(
                Time::from_seconds(Rational::new(1, 47)),
                FrameRate::FPS_24,
                Rounding::Nearest
            ),
            Time::from_seconds(Rational::new(1, 24))
        );
    }
}
