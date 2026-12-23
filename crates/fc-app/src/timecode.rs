//! Timecode and short duration labels.
//!
//! Timecode counts whole frames at the sequence rate. Fractional rates such as 23.976 count at
//! their nominal integer rate (24) without dropping frame numbers, as editors do for
//! non-drop-frame timecode, and use `;` before the frame field so they are recognizable.

use fc_core::{FrameRate, Rounding, Time};

/// Frames per timecode second: the rate rounded up to a whole number (24000/1001 -> 24).
pub fn nominal_fps(rate: FrameRate) -> i64 {
    rate.as_rational().ceil().max(1)
}

/// `HH:MM:SS:FF` for the frame that contains `time`.
pub fn timecode(time: Time, rate: FrameRate) -> String {
    timecode_of_frame(rate.frame_at(time, Rounding::Down), rate)
}

/// `HH:MM:SS:FF` for frame `index` of a timeline running at `rate`.
pub fn timecode_of_frame(index: i64, rate: FrameRate) -> String {
    let fps = nominal_fps(rate);
    let sign = if index < 0 { "-" } else { "" };
    let index = index.unsigned_abs() as i64;
    let frames = index % fps;
    let secs = index / fps;
    let sep = if rate.as_rational().den() == 1 {
        ':'
    } else {
        ';'
    };
    format!(
        "{sign}{:02}:{:02}:{:02}{sep}{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        frames
    )
}

/// Timecode of the picture a clip shows from `time`: of the frame nearest to it, because
/// files round their timestamps and rarely say exactly when a nominal frame starts.
pub fn picture_timecode(time: Time, rate: FrameRate) -> String {
    timecode_of_frame(rate.frame_at(time, Rounding::Nearest), rate)
}

/// [`out_timecode`] for the end of a clip's picture (see [`picture_timecode`]).
pub fn picture_out_timecode(end: Time, rate: FrameRate) -> String {
    timecode_of_frame((rate.frame_at(end, Rounding::Nearest) - 1).max(0), rate)
}

/// Timecode of the last frame before an exclusive end such as an out mark or a clip end:
/// an out mark set on frame 72 is stored as the start of frame 73 and shown as frame 72.
pub fn out_timecode(end: Time, rate: FrameRate) -> String {
    timecode_of_frame((rate.frame_at(end, Rounding::Up) - 1).max(0), rate)
}

/// A duration or offset in messages and readouts: `seconds:frames` below one minute (`1:00`,
/// `0:12`), timecode from a minute on. Negative values start with `−`.
pub fn copy_frames(index: i64, rate: FrameRate) -> String {
    let fps = nominal_fps(rate);
    let sign = if index < 0 { "\u{2212}" } else { "" };
    let n = index.unsigned_abs() as i64;
    if n < 60 * fps {
        format!("{sign}{}:{:02}", n / fps, n % fps)
    } else {
        format!("{sign}{}", timecode_of_frame(n, rate))
    }
}

/// [`copy_frames`] for a duration, in whole frames (rounded toward zero).
pub fn copy_time(time: Time, rate: FrameRate) -> String {
    let frames = rate.frame_at(
        if time.is_negative() { -time } else { time },
        Rounding::Down,
    );
    copy_frames(if time.is_negative() { -frames } else { frames }, rate)
}

/// Reads a typed duration in frames: as [`copy_frames`] writes it (`0:12`, `1:00`, up to full
/// timecode), a number of frames (`12`, `12f`) or of seconds (`1.5s`).
pub fn parse_frames(text: &str, rate: FrameRate) -> Option<i64> {
    let t = text.trim().to_lowercase();
    let digits = |s: &str| -> Option<i64> {
        (!s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    if t.contains([':', ';']) {
        let mut parts = t.rsplit([':', ';']);
        let mut frames = digits(parts.next()?)?;
        let mut unit = nominal_fps(rate);
        for (i, part) in parts.enumerate() {
            if i >= 3 {
                return None;
            }
            // `:12` is twelve frames.
            let n = if part.is_empty() { 0 } else { digits(part)? };
            frames = frames.checked_add(n.checked_mul(unit)?)?;
            unit *= 60;
        }
        return Some(frames);
    }
    if let Some(seconds) = t.strip_suffix('s') {
        let seconds: f64 = seconds.trim().replace(',', ".").parse().ok()?;
        return (0.0..=1e6)
            .contains(&seconds)
            .then(|| (seconds * rate.as_f64()).round() as i64);
    }
    digits(t.strip_suffix('f').unwrap_or(&t).trim())
}

/// Compact ruler label: `MM:SS` below an hour, `H:MM:SS` above, plus `:FF` when the label does
/// not fall on a whole second.
pub fn ruler_label(index: i64, rate: FrameRate) -> String {
    let fps = nominal_fps(rate);
    let index = index.max(0);
    let frames = index % fps;
    let secs = index / fps;
    let mut s = if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    } else {
        format!("{:02}:{:02}", secs / 60, secs % 60)
    };
    if frames != 0 {
        s.push_str(&format!(":{frames:02}"));
    }
    s
}

/// Short duration for media lists: `M:SS`, or `H:MM:SS` from an hour, to the nearest second, as
/// photo and file browsers and other editors' media lists have it: a clip of 11.97 s is `0:12`.
/// Only nothing at all is `0:00`.
pub fn short_duration(duration: Time) -> String {
    // In 128 bits, where the length of no file overflows.
    let (num, den) = (duration.seconds().num(), duration.seconds().den());
    let (num, den) = (i128::from(num), i128::from(den));
    let nearest = (2 * num + den).div_euclid(2 * den);
    let secs = nearest.max(i128::from(duration > Time::ZERO));
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// Frame rate for status text: `24 fps`, `23.976 fps`.
pub fn rate_label(rate: FrameRate) -> String {
    let r = rate.as_rational();
    if r.den() == 1 {
        format!("{} fps", r.num())
    } else {
        let s = format!("{:.3}", r.to_f64());
        format!("{} fps", s.trim_end_matches('0').trim_end_matches('.'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_durations_read_as_they_are_written() {
        let rate = FrameRate::FPS_24;
        for n in [0, 1, 12, 24, 100, 1439, 1440, 90_000] {
            assert_eq!(parse_frames(&copy_frames(n, rate), rate), Some(n), "{n}");
        }
        for (text, frames) in [
            (" 12 ", 12),
            ("12f", 12),
            (":12", 12),
            ("1:0", 24),
            ("0:30", 30),
            ("1.5s", 36),
            ("0,5 s", 12),
            ("1:00:00", 1440),
        ] {
            assert_eq!(parse_frames(text, rate), Some(frames), "{text:?}");
        }
        let ntsc = FrameRate::new(24000, 1001);
        assert_eq!(parse_frames("1:00", ntsc), Some(24));
        assert_eq!(parse_frames("00:01:00;00", ntsc), Some(1440));
        for text in [
            "",
            "abc",
            "-3",
            "1:",
            "1:x",
            "nan s",
            "1:1:1:1:1",
            "99999999999",
        ] {
            assert_eq!(parse_frames(text, rate), None, "{text:?}");
        }
    }
    use fc_core::Rational;

    #[test]
    fn integer_rate_timecode() {
        let r = FrameRate::FPS_24;
        assert_eq!(timecode(Time::ZERO, r), "00:00:00:00");
        assert_eq!(timecode_of_frame(23, r), "00:00:00:23");
        assert_eq!(timecode_of_frame(24, r), "00:00:01:00");
        assert_eq!(timecode_of_frame(24 * 3661 + 5, r), "01:01:01:05");
        // A time inside a frame shows that frame.
        let mid = Time::from_seconds(Rational::new(3, 48)); // 1.5 frames
        assert_eq!(timecode(mid, r), "00:00:00:01");
        assert_eq!(timecode_of_frame(-1, r), "-00:00:00:01");
        assert_eq!(out_timecode(r.time_of_frame(73), r), "00:00:03:00");
        assert_eq!(out_timecode(Time::ZERO, r), "00:00:00:00");
    }

    #[test]
    fn pictures_with_rounded_timestamps_keep_their_frame_numbers() {
        let rate = FrameRate::new(24_000, 1001);
        // What a file that counts milliseconds says of frames 0 to 99.
        let ms = fc_core::TimeBase::new(1, 1000);
        let rounded = |i| {
            let ticks = rate.time_of_frame(i).to_ticks(ms, Rounding::Nearest);
            Time::from_ticks(ticks, ms)
        };
        for i in 0..100 {
            let label = timecode_of_frame(i, rate);
            assert_eq!(picture_timecode(rounded(i), rate), label);
            assert_eq!(picture_out_timecode(rounded(i + 1), rate), label);
        }
    }

    #[test]
    fn fractional_rate_counts_nominal_frames() {
        let ntsc = FrameRate::new(24000, 1001);
        assert_eq!(nominal_fps(ntsc), 24);
        assert_eq!(timecode_of_frame(24, ntsc), "00:00:01;00");
        // 1001 real seconds hold exactly 24000 frames: 1000 timecode seconds.
        assert_eq!(timecode(Time::from_secs_int(1001), ntsc), "00:16:40;00");
        assert_eq!(nominal_fps(FrameRate::new(60000, 1001)), 60);
    }

    #[test]
    fn labels() {
        let r = FrameRate::FPS_24;
        assert_eq!(ruler_label(0, r), "00:00");
        assert_eq!(ruler_label(24 * 75, r), "01:15");
        assert_eq!(ruler_label(24 * 75 + 12, r), "01:15:12");
        assert_eq!(ruler_label(24 * 3725, r), "1:02:05");
        assert_eq!(short_duration(Time::from_secs_int(252)), "4:12");
        assert_eq!(short_duration(Time::from_secs_int(3725)), "1:02:05");
        // To the nearest second, up to the next minute and hour too.
        for (thousandths, text) in [
            (0, "0:00"),
            (-500, "0:00"),
            (40, "0:01"),
            (11_499, "0:11"),
            (11_500, "0:12"),
            (11_970, "0:12"),
            (59_600, "1:00"),
            (3_599_700, "1:00:00"),
        ] {
            let length = Time::from_seconds(Rational::new(thousandths, 1000));
            assert_eq!(short_duration(length), text, "{thousandths} ms");
        }
        assert!(short_duration(Time::from_secs_int(i64::MAX)).ends_with(":07"));
        assert_eq!(rate_label(r), "24 fps");
        assert_eq!(rate_label(FrameRate::new(24000, 1001)), "23.976 fps");
        assert_eq!(rate_label(FrameRate::new(30000, 1001)), "29.97 fps");
        assert_eq!(copy_frames(24, r), "1:00");
        assert_eq!(copy_frames(12, r), "0:12");
        assert_eq!(copy_frames(-12, r), "\u{2212}0:12");
        assert_eq!(copy_frames(24 * 61 + 3, r), "00:01:01:03");
        assert_eq!(copy_time(r.time_of_frame(36), r), "1:12");
        assert_eq!(copy_time(-r.time_of_frame(5), r), "\u{2212}0:05");
        // Part of a frame does not count.
        let mid = r.time_of_frame(5) + Time::from_seconds(Rational::new(1, 100));
        assert_eq!(copy_time(mid, r), "0:05");
    }
}
