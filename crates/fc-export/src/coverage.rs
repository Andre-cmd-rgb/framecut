//! Whether a source's pictures cover the time a clip shows, so an export never holds one
//! picture over time it doesn't cover, unless the file was made that way: then every player
//! and the preview hold it too, and there is nothing to copy again.

use fc_core::{Rational, Time};

/// How much longer than its own duration the time until the next picture may be before
/// pictures count as missing, in quarters: variable frame rates and timestamp rounding
/// stretch an interval a little, 3:2 pulldown by half (one picture of every two shown for
/// three fields, rounded either way in the stream's time base), a lost picture doubles it.
const MAX_STRETCH_QUARTERS: i64 = 7;

/// How many pictures' time a file may say it goes on after its last one: as many as H.264 and
/// HEVC can store ahead of ones shown before them, which is what cutting without encoding
/// leaves out. Files that say more lost pictures (half-copied ones, when nothing else shows it).
const MAX_LEFT_OUT: i64 = 16;

fn secs(t: Time) -> String {
    format!("{:.3} s", t.as_secs_f64())
}

/// Why a picture at `pts` showing for `len` (its duration), followed by one at `next` (`None`
/// at the end of the stream), doesn't belong at source time `t`, if it doesn't. Exporting it
/// there would hold a picture over time it doesn't cover: pictures are missing (damaged or
/// skipped by the decoder), or the source ends before the clip does, or starts after it.
/// Without a known `len` nothing can be told.
pub(crate) fn coverage_gap(
    pts: Time,
    len: Option<Time>,
    next: Option<Time>,
    t: Time,
) -> Option<String> {
    let len = len.filter(|l| *l > Time::ZERO)?;
    if t < pts {
        // Before the first picture, by more than a picture: the source starts later.
        return (pts - t > len).then(|| format!("the source's first picture is at {}", secs(pts)));
    }
    let end = pts + len;
    if t < end {
        return None;
    }
    match next {
        Some(next)
            if (next - pts).seconds() * Rational::from_int(4)
                <= len.seconds() * Rational::from_int(MAX_STRETCH_QUARTERS) =>
        {
            None
        }
        Some(next) => Some(format!(
            "the pictures between {} and {} are missing (damaged or unreadable)",
            secs(end),
            secs(next)
        )),
        // The last picture may stand for one more picture's time, as the first may before
        // the start: the stream duration that bounds a clip and the end of the last picture
        // are rounded apart (time bases, edit lists), so a clip's last frame can start just
        // past it. Longer is a frozen tail.
        None if t < end + len => None,
        None => Some(format!("the source's pictures end at {}", secs(end))),
    }
}

/// Where a source's pictures start and end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Span {
    pub first: Time,
    pub last: Time,
    /// How long the last picture is shown, and any that doesn't say.
    pub len: Time,
    /// Where the stream says it ends, unless the file was cut off.
    pub declared: Option<Time>,
}

impl Span {
    /// Whether the last picture is still on screen at `t`: for as long as one more, which
    /// [`coverage_gap`] allows too, and up to where the stream says it ends, if that is near.
    /// Clips used to be as long as that, whether there were pictures up to there or not.
    pub fn holds_last(&self, t: Time) -> bool {
        let end = self.last + self.len;
        let left_out = self.len.scale(Rational::from_int(MAX_LEFT_OUT));
        t < end + self.len || self.declared.is_some_and(|d| t < d && d <= end + left_out)
    }

    /// Why no picture belongs at source time `t`, if `t` is before the first or after the
    /// last one. Between them only decoding can tell.
    pub fn gap(&self, t: Time) -> Option<String> {
        match t < self.first {
            true => coverage_gap(self.first, Some(self.len), None, t),
            false if self.holds_last(t) => None,
            false => coverage_gap(self.last, Some(self.len), None, t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Source time in 1/30 s frames.
    fn f(n: i64) -> Time {
        Time::from_seconds(Rational::new(n, 30))
    }

    #[test]
    fn a_picture_covers_its_own_interval_only() {
        let len = Some(f(1));
        // Inside the picture, and up to the next one when they follow each other.
        assert_eq!(coverage_gap(f(10), len, Some(f(11)), f(10)), None);
        assert_eq!(
            coverage_gap(
                f(10),
                len,
                Some(f(11)),
                f(11) - Time::from_seconds(Rational::new(1, 1000))
            ),
            None
        );
        // A small stretch (variable frame rate, rounding) is fine.
        let stretched = f(11) + Time::from_seconds(Rational::new(1, 120));
        assert_eq!(coverage_gap(f(10), len, Some(stretched), f(11)), None);

        // 3:2 pulldown: every other picture shown for half as long again, its time rounded
        // up in a 90 kHz time base (4505 ticks after a 3003-tick picture).
        let tick = |n: i64| Time::from_seconds(Rational::new(n, 90_000));
        assert_eq!(
            coverage_gap(tick(0), Some(tick(3003)), Some(tick(4505)), tick(4000)),
            None
        );
        // A lost picture: the one before it would be held in its place.
        let gap = coverage_gap(f(10), len, Some(f(12)), f(11)).unwrap();
        assert!(gap.contains("missing") && gap.contains("0.367 s"), "{gap}");
        // The source ends before the clip: the last picture would freeze. Up to one more
        // picture's time is rounding between the stream's duration and its last picture.
        assert_eq!(coverage_gap(f(10), len, None, f(10)), None);
        assert_eq!(coverage_gap(f(10), len, None, f(11)), None);
        let end = coverage_gap(f(10), len, None, f(12)).unwrap();
        assert!(end.contains("end at 0.367 s"), "{end}");
        // The source starts after the clip: more than a picture before the first one.
        assert_eq!(coverage_gap(f(10), len, Some(f(11)), f(9)), None);
        let start = coverage_gap(f(10), len, Some(f(11)), f(8)).unwrap();
        assert!(start.contains("first picture"), "{start}");

        // Without a duration nothing can be told.
        assert_eq!(coverage_gap(f(10), None, None, f(40)), None);
        assert_eq!(coverage_gap(f(10), Some(Time::ZERO), None, f(40)), None);
    }

    #[test]
    fn the_last_picture_is_held_as_long_as_the_file_says() {
        let span = |declared: Option<Time>| Span {
            first: f(2),
            last: f(20),
            len: f(1),
            declared,
        };
        // To the end of the last picture and one more, like any other.
        for whole in [span(None), span(Some(f(21))), span(Some(f(3)))] {
            let gaps = (0..=24).map(|n| whole.gap(f(n)).is_some());
            let gaps: Vec<i64> = (0..).zip(gaps).filter(|g| g.1).map(|g| g.0).collect();
            assert_eq!(gaps, [0, 22, 23, 24], "{whole:?}");
        }
        assert!(span(None).gap(f(22)).unwrap().contains("end at 0.700 s"));
        // The stream says it goes on.
        let longer = span(Some(f(24)));
        assert_eq!(longer.gap(f(23)), None);
        assert!(longer.gap(f(24)).is_some());
        // For longer than any cut explains: the rest of the file is gone.
        assert_eq!(span(Some(f(37))).gap(f(36)), None);
        assert!(span(Some(f(38))).gap(f(23)).is_some());
    }
}
