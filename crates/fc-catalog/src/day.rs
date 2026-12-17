//! Recording days: when a clip was shot, as the camera operator's calendar date.
//!
//! Sources, best first:
//!
//! 1. A container tag with local wall-clock time and its offset, such as QuickTime's
//!    `com.apple.quicktime.creationdate` (`2026-06-10T13:10:20+0200`). The date as written is
//!    the day the operator lived.
//! 2. A camera clip name with the recording time in it, `A001_MMDDHHMM_C053`: local month,
//!    day, hour and minute. The year comes from file metadata (the UTC tag or the modified
//!    time), choosing the year that puts the date nearest to that instant.
//! 3. A UTC tag such as `creation_time`. Its date can be a day off from the local date, which
//!    is why the clip name ranks above it.
//! 4. The file's modified time, read as a UTC date (the catalog has no time zone database).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::file::FileTime;

/// Tags holding local wall-clock time with an offset, best first.
pub const LOCAL_TIME_TAGS: &[&str] = &["com.apple.quicktime.creationdate"];
/// Tags holding a UTC instant, best first.
pub const UTC_TIME_TAGS: &[&str] = &["creation_time"];

/// A proleptic Gregorian calendar date.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CalendarDate {
    year: i32,
    month: u8,
    day: u8,
}

impl CalendarDate {
    /// A valid date, or `None`.
    pub fn new(year: i32, month: u8, day: u8) -> Option<CalendarDate> {
        let valid = (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month);
        valid.then_some(CalendarDate { year, month, day })
    }

    pub fn year(self) -> i32 {
        self.year
    }

    pub fn month(self) -> u8 {
        self.month
    }

    pub fn day(self) -> u8 {
        self.day
    }

    /// Days since 1970-01-01 (negative before).
    pub fn days_since_epoch(self) -> i64 {
        // Howard Hinnant's days_from_civil.
        let (m, d) = (i64::from(self.month), i64::from(self.day));
        let y = i64::from(self.year) - i64::from(m <= 2);
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// The date `days` after 1970-01-01.
    pub fn from_days_since_epoch(days: i64) -> CalendarDate {
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
        let year = yoe + era * 400 + i64::from(month <= 2);
        CalendarDate {
            year: year as i32,
            month,
            day,
        }
    }
}

impl fmt::Display for CalendarDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

impl fmt::Debug for CalendarDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CalendarDate({self})")
    }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Where a recording day came from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DaySource {
    /// A tag with local time and offset.
    LocalTag { key: String },
    /// The camera clip name (`A001_MMDDHHMM_Cnnn`), year from file metadata.
    ClipName,
    /// A UTC tag; the local date may differ by a day.
    UtcTag { key: String },
    /// The file's modified time, as a UTC date.
    FileModified,
}

/// The day a clip was recorded and, when known, the time of day for sorting.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecordingDay {
    pub date: CalendarDate,
    /// Seconds since midnight in the same clock as `date`.
    pub seconds_of_day: Option<u32>,
    pub source: DaySource,
}

/// The time zone part of a tag value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    /// No zone given.
    Floating,
    /// `Z`: a UTC instant.
    Utc,
    /// An explicit offset in minutes east of UTC (`+0200` is 120).
    Offset(i32),
}

/// A date and time parsed from a metadata tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagDateTime {
    pub date: CalendarDate,
    pub seconds_of_day: u32,
    pub zone: Zone,
}

impl TagDateTime {
    /// Seconds since the Unix epoch. Floating times are read as UTC.
    pub fn unix_seconds(&self) -> i64 {
        let offset = match self.zone {
            Zone::Offset(minutes) => i64::from(minutes) * 60,
            Zone::Utc | Zone::Floating => 0,
        };
        self.date.days_since_epoch() * 86_400 + i64::from(self.seconds_of_day) - offset
    }
}

fn digits(s: &[u8]) -> Option<u32> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.iter().try_fold(0u32, |n, &b| {
        n.checked_mul(10)?.checked_add(u32::from(b - b'0'))
    })
}

/// Parses ISO 8601-style tag values: `2026-06-10T13:10:20+0200`,
/// `2026-06-10T11:10:20.000000Z`, `2026-06-10 13:10:20`, `2026:06:10 13:10:20` or a bare
/// date. Fractional seconds are dropped.
pub fn parse_tag_datetime(value: &str) -> Option<TagDateTime> {
    let b = value.trim().as_bytes();
    if b.len() < 10 || !matches!(b[4], b'-' | b':') || b[7] != b[4] {
        return None;
    }
    let year = digits(&b[0..4])? as i32;
    let date = CalendarDate::new(year, digits(&b[5..7])? as u8, digits(&b[8..10])? as u8)?;
    if b.len() == 10 {
        return Some(TagDateTime {
            date,
            seconds_of_day: 0,
            zone: Zone::Floating,
        });
    }
    if !matches!(b[10], b'T' | b't' | b' ') || b.len() < 16 || b[13] != b':' {
        return None;
    }
    let hour = digits(&b[11..13])?;
    let minute = digits(&b[14..16])?;
    let mut pos = 16;
    let mut second = 0;
    if b.get(pos) == Some(&b':') {
        second = digits(b.get(pos + 1..pos + 3)?)?;
        pos += 3;
    }
    if matches!(b.get(pos), Some(b'.' | b',')) {
        let start = pos + 1;
        pos = start;
        while b.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return None;
        }
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let rest = &b[pos..];
    let zone = match rest {
        [] => Zone::Floating,
        [b'Z' | b'z'] => Zone::Utc,
        [sign @ (b'+' | b'-'), tail @ ..] => {
            let (hh, mm) = match tail {
                [h1, h2] => (digits(&[*h1, *h2])?, 0),
                [h1, h2, m1, m2] | [h1, h2, b':', m1, m2] => {
                    (digits(&[*h1, *h2])?, digits(&[*m1, *m2])?)
                }
                _ => return None,
            };
            if hh > 23 || mm > 59 {
                return None;
            }
            let minutes = (hh * 60 + mm) as i32;
            Zone::Offset(if *sign == b'-' { -minutes } else { minutes })
        }
        _ => return None,
    };
    Some(TagDateTime {
        date,
        seconds_of_day: hour * 3600 + minute * 60 + second.min(59),
        zone,
    })
}

/// Month, day, hour and minute from a camera clip name such as `A001_06101310_C053.mov`
/// (camera letter, three-digit reel, `MMDDHHMM`, `C` and the clip number).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipNameStamp {
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
}

impl ClipNameStamp {
    /// The date in the year that puts it closest to `reference` (Unix seconds), so a clip
    /// shot on 31 December is not filed under the next year by a UTC timestamp.
    pub fn date_near(&self, reference: i64) -> Option<CalendarDate> {
        let ref_day = reference.div_euclid(86_400);
        let year = CalendarDate::from_days_since_epoch(ref_day).year();
        [year - 1, year, year + 1]
            .into_iter()
            .filter_map(|y| CalendarDate::new(y, self.month, self.day))
            .min_by_key(|d| (d.days_since_epoch() - ref_day).abs())
    }
}

/// Parses a camera clip name; see [`ClipNameStamp`].
pub fn parse_clip_name(file_name: &str) -> Option<ClipNameStamp> {
    let b = file_name.as_bytes();
    if b.len() < 16
        || !b[0].is_ascii_alphabetic()
        || !b[1..4].iter().all(u8::is_ascii_digit)
        || b[4] != b'_'
        || !b[5..13].iter().all(u8::is_ascii_digit)
        || b[13] != b'_'
        || !matches!(b[14], b'C' | b'c')
        || !b[15].is_ascii_digit()
    {
        return None;
    }
    let two = |i: usize| digits(&b[i..i + 2]).map(|n| n as u8);
    let stamp = ClipNameStamp {
        month: two(5)?,
        day: two(7)?,
        hour: two(9)?,
        minute: two(11)?,
    };
    let valid = (1..=12).contains(&stamp.month)
        && (1..=31).contains(&stamp.day)
        && stamp.hour < 24
        && stamp.minute < 60;
    valid.then_some(stamp)
}

/// Works out the recording day from container tags, the file name and the modified time.
/// See the module documentation for the order.
pub fn recording_day(
    tags: &BTreeMap<String, String>,
    file_name: Option<&str>,
    modified: Option<FileTime>,
) -> Option<RecordingDay> {
    recording_day_from_maps(tags, None, file_name, modified)
}

/// Like [`recording_day`], checking `primary` (container tags) before `fallback` (stream tags)
/// without allocating a merged map.
pub(crate) fn recording_day_from_maps(
    primary: &BTreeMap<String, String>,
    fallback: Option<&BTreeMap<String, String>>,
    file_name: Option<&str>,
    modified: Option<FileTime>,
) -> Option<RecordingDay> {
    let parsed = |key: &str| {
        primary
            .get(key)
            .or_else(|| fallback.and_then(|m| m.get(key)))
            .and_then(|v| parse_tag_datetime(v))
    };

    for key in LOCAL_TIME_TAGS {
        if let Some(dt) = parsed(key)
            && dt.zone != Zone::Utc
        {
            return Some(RecordingDay {
                date: dt.date,
                seconds_of_day: Some(dt.seconds_of_day),
                source: DaySource::LocalTag {
                    key: (*key).to_string(),
                },
            });
        }
    }

    // A UTC instant, from a UTC tag or a "local" tag that turned out to be in UTC.
    let utc = LOCAL_TIME_TAGS
        .iter()
        .chain(UTC_TIME_TAGS)
        .find_map(|key| parsed(key).map(|dt| (*key, dt.unix_seconds())));

    if let Some(stamp) = file_name.and_then(parse_clip_name) {
        let reference = utc.map(|(_, secs)| secs).or(modified.map(|m| m.secs));
        if let Some(date) = reference.and_then(|r| stamp.date_near(r)) {
            return Some(RecordingDay {
                date,
                seconds_of_day: Some(u32::from(stamp.hour) * 3600 + u32::from(stamp.minute) * 60),
                source: DaySource::ClipName,
            });
        }
    }

    let from_unix = |secs: i64, source| RecordingDay {
        date: CalendarDate::from_days_since_epoch(secs.div_euclid(86_400)),
        seconds_of_day: Some(secs.rem_euclid(86_400) as u32),
        source,
    };
    if let Some((key, secs)) = utc {
        return Some(from_unix(
            secs,
            DaySource::UtcTag {
                key: key.to_string(),
            },
        ));
    }
    modified.map(|m| from_unix(m.secs, DaySource::FileModified))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u8, d: u8) -> CalendarDate {
        CalendarDate::new(y, m, d).unwrap()
    }

    fn tags(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn calendar_round_trips_through_day_numbers() {
        assert_eq!(date(1970, 1, 1).days_since_epoch(), 0);
        assert_eq!(date(2000, 3, 1).days_since_epoch(), 11_017);
        assert_eq!(date(1969, 12, 31).days_since_epoch(), -1);
        for days in (-800_000..800_000).step_by(997) {
            let d = CalendarDate::from_days_since_epoch(days);
            assert_eq!(d.days_since_epoch(), days, "{d}");
            assert!(CalendarDate::new(d.year(), d.month(), d.day()).is_some());
        }
        assert!(CalendarDate::new(2026, 2, 29).is_none());
        assert!(CalendarDate::new(2024, 2, 29).is_some());
        assert!(CalendarDate::new(2026, 13, 1).is_none());
        assert_eq!(date(2026, 6, 10).to_string(), "2026-06-10");
    }

    #[test]
    fn parses_tag_formats() {
        let local = parse_tag_datetime("2026-06-10T13:10:20+0200").unwrap();
        assert_eq!(local.date, date(2026, 6, 10));
        assert_eq!(local.seconds_of_day, 13 * 3600 + 10 * 60 + 20);
        assert_eq!(local.zone, Zone::Offset(120));

        let utc = parse_tag_datetime("2026-06-10T11:10:20.000000Z").unwrap();
        assert_eq!(utc.zone, Zone::Utc);
        assert_eq!(local.unix_seconds(), utc.unix_seconds());

        let west = parse_tag_datetime("2026-07-29T21:19:27-05:30").unwrap();
        assert_eq!(west.zone, Zone::Offset(-330));
        assert_eq!(
            parse_tag_datetime("2026:06:10 13:10:20").unwrap().zone,
            Zone::Floating
        );
        assert_eq!(
            parse_tag_datetime("2026-06-10").unwrap().date,
            date(2026, 6, 10)
        );
        for bad in [
            "",
            "yesterday",
            "2026-13-10T00:00:00Z",
            "2026-02-30",
            "2026-06-10T25:00:00",
            "2026-06-10T10:00:00+2",
            "2026-06-10T10:00:00.Z",
            "2026-06-10X10:00:00",
        ] {
            assert_eq!(parse_tag_datetime(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn parses_clip_names() {
        let s = parse_clip_name("A001_06101310_C053.mov").unwrap();
        assert_eq!((s.month, s.day, s.hour, s.minute), (6, 10, 13, 10));
        assert!(parse_clip_name("B002_12312359_C1234_P.mov").is_some());
        for bad in [
            "C053.mov",
            "A001_13101310_C053.mov",
            "A001_06101370_C053.mov",
            "A001-06101310_C053.mov",
            "A001_06101310_X053.mov",
            "IMG_1234.MOV",
        ] {
            assert_eq!(parse_clip_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn clip_name_year_is_nearest_to_the_reference() {
        let s = parse_clip_name("A001_12312330_C001.mov").unwrap();
        // UTC instant just after new year: the clip belongs to 31 December of the old year.
        let new_year = date(2027, 1, 1).days_since_epoch() * 86_400 + 3600;
        assert_eq!(s.date_near(new_year), Some(date(2026, 12, 31)));
        let leap = parse_clip_name("A001_02291200_C001.mov").unwrap();
        let ref_2025 = date(2025, 3, 1).days_since_epoch() * 86_400;
        assert_eq!(leap.date_near(ref_2025), Some(date(2024, 2, 29)));
    }

    #[test]
    fn local_tag_wins() {
        let t = tags(&[
            ("creation_time", "2026-06-10T23:30:00.000000Z"),
            (
                "com.apple.quicktime.creationdate",
                "2026-06-11T01:30:00+0200",
            ),
        ]);
        let day = recording_day(&t, Some("A001_06110130_C001.mov"), None).unwrap();
        assert_eq!(day.date, date(2026, 6, 11));
        assert!(matches!(day.source, DaySource::LocalTag { .. }));
    }

    #[test]
    fn clip_name_beats_a_utc_tag_that_crossed_midnight() {
        // 01:30 local on 11 June in UTC+2 is 23:30 UTC on 10 June.
        let t = tags(&[("creation_time", "2026-06-10T23:30:00.000000Z")]);
        let day = recording_day(&t, Some("A001_06110130_C001.mov"), None).unwrap();
        assert_eq!(day.date, date(2026, 6, 11));
        assert_eq!(day.source, DaySource::ClipName);
        assert_eq!(day.seconds_of_day, Some(5400));

        let utc_only = recording_day(&t, Some("clip.mov"), None).unwrap();
        assert_eq!(utc_only.date, date(2026, 6, 10));
        assert!(matches!(utc_only.source, DaySource::UtcTag { .. }));
    }

    #[test]
    fn clip_name_takes_its_year_from_the_modified_time() {
        let modified = FileTime {
            secs: date(2026, 7, 20).days_since_epoch() * 86_400 + 18 * 3600,
            nanos: 0,
        };
        let day = recording_day(
            &BTreeMap::new(),
            Some("A001_07201956_C119.mov"),
            Some(modified),
        )
        .unwrap();
        assert_eq!(day.date, date(2026, 7, 20));
        assert_eq!(day.source, DaySource::ClipName);
    }

    #[test]
    fn falls_back_to_modified_time() {
        let modified = FileTime {
            secs: date(2026, 8, 8).days_since_epoch() * 86_400 + 60,
            nanos: 0,
        };
        let day = recording_day(&BTreeMap::new(), Some("holiday.mp4"), Some(modified)).unwrap();
        assert_eq!(day.date, date(2026, 8, 8));
        assert_eq!(day.source, DaySource::FileModified);
        assert_eq!(recording_day(&BTreeMap::new(), Some("x.mp4"), None), None);
    }

    #[test]
    fn a_utc_value_in_a_local_tag_is_treated_as_utc() {
        let t = tags(&[("com.apple.quicktime.creationdate", "2026-06-10T23:30:00Z")]);
        let day = recording_day(&t, None, None).unwrap();
        assert_eq!(day.date, date(2026, 6, 10));
        assert!(matches!(day.source, DaySource::UtcTag { .. }));
    }
}
