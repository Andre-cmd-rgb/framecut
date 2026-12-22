//! When every picture of a video stream is shown.
//!
//! Footage does not always follow its nominal frame rate: phones and screen recorders write
//! variable frame rates, and cameras drift a little below the rate on the label. Whoever
//! steps through a file or marks a range in it goes by these times, not by a frame grid.
//!
//! The times stay the file's own integer ticks and are stored as runs of evenly spaced
//! pictures, so a constant-rate file costs a few bytes whatever its length.

use fc_core::{Rounding, Time, TimeBase};

/// Evenly spaced pictures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    /// Index of the first picture.
    index: usize,
    /// Its time, in ticks.
    start: i64,
    /// Ticks from each picture to the next. Positive.
    step: i64,
}

/// The presentation times of a stream's pictures, in order. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameTimes {
    base: TimeBase,
    runs: Vec<Run>,
    len: usize,
    /// When the last picture ends, in ticks.
    end: i64,
}

impl FrameTimes {
    /// The pictures shown at `ticks` of `base`, in any order (decoders' order, for one). Two
    /// at the same tick count once: only one of them is ever seen. `last_duration` is how
    /// long the last picture is shown, when the file says so; without it, as long as the one
    /// before. `None` when there are no pictures, or their times cannot be represented.
    pub fn new(
        base: TimeBase,
        mut ticks: Vec<i64>,
        last_duration: Option<i64>,
    ) -> Option<FrameTimes> {
        if !ticks.is_sorted() {
            ticks.sort_unstable();
        }
        ticks.dedup();
        let (&first, &last) = (ticks.first()?, ticks.last()?);
        let before = ticks.len().checked_sub(2).map(|i| ticks[i]);
        let duration = last_duration
            .filter(|d| *d > 0)
            .or_else(|| last.checked_sub(before?))
            .unwrap_or(1);
        let end = last.checked_add(duration)?;
        // Everything between these two is representable once they are.
        Time::checked_from_ticks(first, base).ok()?;
        Time::checked_from_ticks(end, base).ok()?;
        end.checked_sub(first)?;

        let mut runs: Vec<Run> = Vec::new();
        for (index, pair) in ticks.windows(2).enumerate() {
            let step = pair[1] - pair[0];
            if runs.last().is_none_or(|r| r.step != step) {
                runs.push(Run {
                    index,
                    start: pair[0],
                    step,
                });
            }
        }
        if runs.is_empty() {
            runs.push(Run {
                index: 0,
                start: first,
                step: duration,
            });
        }
        runs.shrink_to_fit();
        Some(FrameTimes {
            base,
            runs,
            len: ticks.len(),
            end,
        })
    }

    /// How many pictures there are; at least one.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// When picture `index` is first shown. Past the last picture, when the last one ends.
    pub fn time(&self, index: usize) -> Time {
        Time::from_ticks(self.tick(index), self.base)
    }

    /// When the last picture ends.
    pub fn end(&self) -> Time {
        Time::from_ticks(self.end, self.base)
    }

    fn tick(&self, index: usize) -> i64 {
        if index >= self.len {
            return self.end;
        }
        let run = &self.runs[self.runs.partition_point(|r| r.index <= index) - 1];
        run.start + (index - run.index) as i64 * run.step
    }

    /// The picture on screen at `time`: the last one shown at or before it, or the first.
    pub fn index_at(&self, time: Time) -> usize {
        let tick = time.to_ticks(self.base, Rounding::Down);
        let after = self.runs.partition_point(|r| r.start <= tick);
        let Some(run) = after.checked_sub(1).map(|i| self.runs[i]) else {
            return 0;
        };
        let next = self.runs.get(after).map_or(self.len, |r| r.index);
        let into = usize::try_from((tick - run.start) / run.step).unwrap_or(usize::MAX);
        run.index.saturating_add(into).min(next - 1)
    }

    /// Whether the pictures are evenly spaced.
    pub fn is_even(&self) -> bool {
        self.runs.len() == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> TimeBase {
        TimeBase::new(1, 1000)
    }

    fn at(ms: i64) -> Time {
        Time::from_ticks(ms, base())
    }

    fn times(ticks: &[i64], last: Option<i64>) -> FrameTimes {
        FrameTimes::new(base(), ticks.to_vec(), last).unwrap()
    }

    #[test]
    fn uneven_pictures_keep_their_own_times() {
        // Decoding order, with a picture shown at the same time as another.
        let ticks = [0, 100, 33, 66, 100, 250, 283, 316, 1000];
        let t = times(&ticks, Some(40));
        assert_eq!(t.len(), 8);
        assert!(!t.is_even());
        let sorted = [0, 33, 66, 100, 250, 283, 316, 1000];
        for (i, ms) in sorted.into_iter().enumerate() {
            assert_eq!(t.time(i), at(ms), "picture {i}");
            assert_eq!(t.index_at(at(ms)), i, "at {ms} ms");
            assert_eq!(t.index_at(at(ms) - at(1)), i.saturating_sub(1));
            assert_eq!(t.index_at(at(ms) + at(1)), i);
        }
        assert_eq!(t.end(), at(1040));
        assert_eq!(t.time(8), at(1040));
        assert_eq!(t.index_at(at(-5)), 0);
        assert_eq!(t.index_at(at(99_999)), 7);
    }

    #[test]
    fn times_between_ticks_show_the_picture_before_them() {
        let t = times(&[0, 33, 66], None);
        // 24 fps: frame 1 starts at 41.67 ms, between two ticks.
        let odd = Time::from_ticks(1, TimeBase::new(1, 24));
        assert_eq!(t.index_at(odd), 1);
    }

    #[test]
    fn even_pictures_take_one_run_whatever_the_length() {
        let ticks: Vec<i64> = (0..100_000).map(|i| 500 + i * 40).collect();
        let t = FrameTimes::new(base(), ticks, None).unwrap();
        assert!(t.is_even());
        assert_eq!(t.runs.len(), 1);
        assert_eq!(t.time(99_999), at(500 + 99_999 * 40));
        assert_eq!(t.index_at(at(500 + 777 * 40 + 39)), 777);
        // No recorded duration: as long as the picture before.
        assert_eq!(t.end(), at(500 + 100_000 * 40));
    }

    #[test]
    fn one_picture_and_none() {
        let t = times(&[7], Some(40));
        assert_eq!((t.len(), t.time(0), t.end()), (1, at(7), at(47)));
        assert_eq!((t.index_at(at(0)), t.index_at(at(99))), (0, 0));
        assert!(times(&[7], None).end() > at(7));
        assert_eq!(FrameTimes::new(base(), vec![], None), None);
    }

    #[test]
    fn times_a_damaged_file_makes_up_are_refused() {
        let huge = FrameTimes::new(base(), vec![0, i64::MAX], Some(40));
        assert_eq!(huge, None);
        let wide = FrameTimes::new(base(), vec![i64::MIN + 1, i64::MAX - 100], Some(1));
        assert_eq!(wide, None);
    }
}
