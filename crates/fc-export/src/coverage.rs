//! Whether a source's pictures cover the time a clip shows, so an export never holds one
//! picture over time it doesn't cover.

use fc_core::{Rational, Time};

/// How much longer than its own duration the time until the next picture may be before
/// pictures count as missing, in quarters: variable frame rates and timestamp rounding
/// stretch an interval a little, 3:2 pulldown by half (one picture of every two shown for
/// three fields, rounded either way in the stream's time base), a lost picture doubles it.
const MAX_STRETCH_QUARTERS: i64 = 7;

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
}
