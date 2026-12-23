//! Mapping between timeline time and screen pixels, zoom and snapping.
//!
//! Pixels are display positions only. Any time that comes back from a pixel position (a click,
//! a drag) is first turned into a whole frame index of the sequence and then into an exact
//! [`Time`] with [`FrameRate::time_of_frame`], so edits always land on the frame grid.

use fc_core::{FrameRate, Rounding, Time};

/// Narrowest zoom: a frame is 1/50 px wide (about 10 minutes of 24 fps on 300 px). Narrower
/// only as far as it takes to show all of a long film ([`TimeScale::narrowest`]).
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

    /// Counts in frames of `rate` from now on, with the same stretch of time in view.
    pub fn set_rate(&mut self, rate: FrameRate) {
        let frames = rate.as_f64() / self.rate.as_f64();
        self.rate = rate;
        self.px_per_frame = (self.px_per_frame / frames).min(MAX_PX_PER_FRAME);
        self.scroll_frames *= frames;
    }

    /// `time` in (fractional) frames. Display only.
    pub fn frames_f64(&self, time: Time) -> f64 {
        (time.seconds() * self.rate.as_rational()).to_f64()
    }

    /// X position of `time`, relative to the left edge of the track area.
    pub fn x_of(&self, time: Time) -> f64 {
        (self.frames_f64(time) - self.scroll_frames) * self.px_per_frame
    }

    /// Where what `was` had at `x` is now, after a scroll or a zoom.
    pub fn x_from(&self, was: &TimeScale, x: f64) -> f64 {
        (x / was.px_per_frame + was.scroll_frames - self.scroll_frames) * self.px_per_frame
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

    /// The zoom that shows all of `film`, and a small margin, in `width` pixels.
    fn fitting(&self, film: Time, width: f64) -> f64 {
        let frames = self.frames_f64(film).max(self.rate.as_f64() * 5.0);
        (width / (frames * 1.05)).min(MAX_PX_PER_FRAME)
    }

    /// The narrowest zoom for `film` in a view `width` pixels wide: all of it can be shown.
    pub fn narrowest(&self, film: Time, width: f64) -> f64 {
        match self.fitting(film, width) {
            fits if fits > 0.0 => fits.min(MIN_PX_PER_FRAME),
            _ => MIN_PX_PER_FRAME,
        }
    }

    /// Multiplies the zoom by `factor`, down to `narrowest`, keeping the time under `anchor_x`
    /// in place.
    pub fn zoom_around(&mut self, factor: f64, anchor_x: f64, narrowest: f64) {
        let anchor_frame = anchor_x / self.px_per_frame + self.scroll_frames;
        // Already narrower (the film got shorter), it stays there.
        let narrowest = narrowest.min(self.px_per_frame);
        self.px_per_frame = (self.px_per_frame * factor).clamp(narrowest, MAX_PX_PER_FRAME);
        self.scroll_frames = (anchor_frame - anchor_x / self.px_per_frame).max(0.0);
    }

    /// Scrolls by `dx` pixels (positive shows later material). Never before zero.
    pub fn scroll_by_px(&mut self, dx: f64) {
        self.scroll_frames = (self.scroll_frames + dx / self.px_per_frame).max(0.0);
    }

    /// Scrolls by `dx` pixels like [`TimeScale::scroll_by_px`], but to the right no further
    /// than the scroll position `limit` (in frames), so a wheel, a swipe's momentum or
    /// auto-scroll can't run on into empty time. A view already past the limit (the sequence
    /// got shorter, or a zoom moved it) stays where it is until it is scrolled back.
    pub fn scroll_by_px_to(&mut self, dx: f64, limit: f64) {
        let from = self.scroll_frames;
        self.scroll_by_px(dx);
        if dx > 0.0 {
            self.scroll_frames = self.scroll_frames.min(limit.max(from));
        }
    }

    /// The scroll position (in frames) that puts `time` `inset` pixels left of the right edge
    /// of a view `width` pixels wide; zero when it is there without scrolling.
    pub fn scroll_showing(&self, time: Time, width: f64, inset: f64) -> f64 {
        (self.frames_f64(time) - (width - inset) / self.px_per_frame).max(0.0)
    }

    /// Fits `duration` (plus a small margin) into `width` pixels and scrolls to the start.
    pub fn fit(&mut self, duration: Time, width: f64) {
        self.px_per_frame = match self.fitting(duration, width) {
            fits if fits > 0.0 => fits,
            _ => MIN_PX_PER_FRAME,
        };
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
            (2 * 3600 * fps, 1800 * fps),
            (6 * 3600 * fps, 3600 * fps),
        ];
        for (major, minor) in candidates {
            if major > 0 && major as f64 * self.px_per_frame >= min_label_px {
                return (major, minor.max(1));
            }
        }
        (24 * 3600 * fps, 6 * 3600 * fps)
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

/// How far things dragged together go so that one of their `edges` meets a target, and that
/// target. The edge that needs the smallest move wins, the earlier one of equals.
pub fn snap_edges(edges: &[Time], targets: &[Time], threshold: Time) -> Option<(Time, Time)> {
    let away = |by: Time| if by < Time::ZERO { -by } else { by };
    let hits = edges.iter().filter_map(|&edge| {
        let (to, hit) = snap_to(edge, targets, threshold);
        hit.then(|| (to - edge, to))
    });
    hits.min_by_key(|(by, _)| away(*by))
}

/// Snaps a dragged range `start..start + len` so either end meets a target. Returns the new
/// start and the target it met. The end that needs the smaller move wins.
pub fn snap_range(
    start: Time,
    len: Time,
    targets: &[Time],
    threshold: Time,
) -> (Time, Option<Time>) {
    match snap_edges(&[start, start + len], targets, threshold) {
        Some((by, target)) => (start + by, Some(target)),
        None => (start, None),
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
    fn another_rate_keeps_the_same_time_in_view() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        s.scroll_frames = 240.0;
        let (left, second) = (s.x_of(secs(10)), s.width_of(secs(1)));
        for rate in [FrameRate::FPS_60, FrameRate::new(24_000, 1001)] {
            s.set_rate(rate);
            assert_eq!(s.rate, rate);
            assert!((s.x_of(secs(10)) - left).abs() < 1e-6, "{s:?}");
            assert!((s.width_of(secs(1)) - second).abs() < 1e-6, "{s:?}");
        }
    }

    /// Of a grabbed clip and all that moves with it, whichever edge is closest to something.
    #[test]
    fn of_several_edges_the_closest_snaps() {
        let edges = [secs(10), secs(12), secs(4), secs(30)];
        let ms = |n| Time::from_seconds(Rational::new(n, 1000));
        let near = ms(500);
        let snap = |targets: &[Time]| snap_edges(&edges, targets, near);
        assert_eq!(snap(&[secs(20)]), None);
        let (a, b) = (ms(4_300), ms(29_900));
        assert_eq!(snap(&[a]), Some((ms(300), a)));
        assert_eq!(snap(&[a, b]), Some((ms(-100), b)));
        // As close: the grabbed clip's.
        let c = ms(9_900);
        assert_eq!(snap(&[b, c]), Some((ms(-100), c)));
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
        s.zoom_around(2.0, anchor_x, MIN_PX_PER_FRAME);
        assert_eq!(s.px_per_frame, 4.0);
        let after = anchor_x / s.px_per_frame + s.scroll_frames;
        assert!((before - after).abs() < 1e-9);
        s.zoom_around(1e9, 0.0, MIN_PX_PER_FRAME);
        assert_eq!(s.px_per_frame, MAX_PX_PER_FRAME);
        s.zoom_around(1e-12, 0.0, MIN_PX_PER_FRAME);
        assert_eq!(s.px_per_frame, MIN_PX_PER_FRAME);
    }

    /// A clip held by the mouse stays under it while the wheel scrolls and zooms.
    #[test]
    fn a_place_is_found_again_after_a_scroll_and_a_zoom() {
        let was = TimeScale::new(FrameRate::FPS_24);
        let mut now = was;
        now.scroll_by_px(500.0);
        assert_eq!(now.x_from(&was, 300.0), -200.0);
        now.zoom_around(2.0, 40.0, MIN_PX_PER_FRAME);
        let place = was.x_of(secs(7));
        assert!((now.x_from(&was, place) - now.x_of(secs(7))).abs() < 1e-9);
        assert_eq!(now.x_from(&now, 12.0), 12.0);
    }

    /// Zoom to fit stopped at 18 minutes of 60 fps in 1300 px: the rest of the film stayed out
    /// of view.
    #[test]
    fn all_of_a_long_film_fits() {
        for (rate, hours, width) in [
            (FrameRate::FPS_60, 1, 1275.0),
            (FrameRate::FPS_24, 4, 800.0),
            (FrameRate::FPS_60, 24, 400.0),
        ] {
            let mut s = TimeScale::new(rate);
            let film = secs(hours * 3600);
            s.fit(film, width);
            assert!((0.9 * width..=width).contains(&s.x_of(film)), "{hours} h");
            let (major, _) = s.ruler_steps(84.0);
            assert!(major as f64 * s.px_per_frame >= 84.0, "{hours} h: {major}");
            // Zoomed in, it can be zoomed out to all of it again, and no further.
            let fits = s.px_per_frame;
            s.zoom_around(8.0, 0.0, s.narrowest(film, width));
            s.zoom_around(1e-6, 0.0, s.narrowest(film, width));
            assert_eq!(s.px_per_frame, fits);
            // The film got short: zooming out doesn't zoom in.
            s.zoom_around(0.5, 0.0, s.narrowest(secs(10), width));
            assert_eq!(s.px_per_frame, fits);
        }
        // A short one can be made smaller than the view, as before.
        let s = TimeScale::new(FrameRate::FPS_24);
        assert_eq!(s.narrowest(secs(60), 1000.0), MIN_PX_PER_FRAME);
        assert_eq!(s.narrowest(secs(60), 0.0), MIN_PX_PER_FRAME);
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

    /// Scrolling right stops where the end of the sequence is still in view; it never jumps
    /// a view back that is already further, and scrolling left is never held.
    #[test]
    fn scrolling_stops_at_the_end_of_the_sequence() {
        let mut s = TimeScale::new(FrameRate::FPS_24);
        s.px_per_frame = 2.0;
        let (end, width) = (secs(100), 1000.0); // 2400 frames, 500 frames in view
        // The end in the middle of the view, and 48 px inside its right edge.
        let middle = s.scroll_showing(end, width, width / 2.0);
        assert_eq!(middle, 2400.0 - 250.0);
        let inside = s.scroll_showing(end, width, 48.0);
        assert_eq!(inside, 2400.0 - 476.0);
        assert!((s.x_of(end) - 4800.0).abs() < 1e-9);
        // A sequence shorter than the view never scrolls.
        assert_eq!(s.scroll_showing(secs(5), width, 48.0), 0.0);

        s.scroll_by_px_to(600.0, middle);
        assert_eq!(s.scroll_frames, 300.0, "inside the sequence: as asked");
        s.scroll_by_px_to(1e9, middle);
        assert_eq!(s.scroll_frames, middle, "held at the limit");
        assert_eq!(s.x_of(end), width / 2.0);
        s.scroll_by_px_to(50.0, middle);
        assert_eq!(s.scroll_frames, middle);
        s.scroll_by_px_to(-100.0, middle);
        assert_eq!(s.scroll_frames, middle - 50.0, "back is free");
        s.scroll_by_px_to(-1e9, middle);
        assert_eq!(s.scroll_frames, 0.0);

        // Already past the limit: stays, never jumps back, and comes back by scrolling left.
        s.scroll_frames = 5000.0;
        s.scroll_by_px_to(40.0, middle);
        assert_eq!(s.scroll_frames, 5000.0);
        s.scroll_by_px_to(-40.0, middle);
        assert_eq!(s.scroll_frames, 4980.0);

        // Hours into a long timeline at 60 fps, a one-pixel scroll still moves by one pixel.
        let mut long = TimeScale::new(FrameRate::FPS_60);
        long.px_per_frame = 60.0;
        long.scroll_frames = 10.0 * 3600.0 * 60.0; // ten hours in
        let x = long.x_of(secs(10 * 3600) + FrameRate::FPS_60.time_of_frame(7));
        assert_eq!(x, 420.0);
        long.scroll_by_px_to(1.0, f64::MAX);
        assert!((long.x_of(secs(10 * 3600)) + 1.0).abs() < 1e-6);
        assert_eq!(
            long.time_at_x(421.0, Rounding::Down),
            secs(10 * 3600) + FrameRate::FPS_60.time_of_frame(7)
        );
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
        assert_eq!(
            snap_range(start, secs(10), &targets, th),
            (secs(10), Some(secs(10)))
        );
        let start = Time::from_seconds(Rational::new(95, 10));
        let len = Time::from_seconds(Rational::new(103, 10));
        // Start 9.5 is 0.5 from 10; end 19.8 is 0.2 from 20: the end wins.
        assert_eq!(
            snap_range(start, len, &targets, th),
            (secs(20) - len, Some(secs(20)))
        );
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
