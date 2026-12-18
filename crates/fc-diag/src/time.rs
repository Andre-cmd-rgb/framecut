//! UTC timestamps without a date crate.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Calendar date and time in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Utc {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub millis: u32,
}

pub(crate) fn since_epoch(t: SystemTime) -> Duration {
    t.duration_since(UNIX_EPOCH).unwrap_or_default()
}

pub(crate) fn unix_millis(t: SystemTime) -> u64 {
    u64::try_from(since_epoch(t).as_millis()).unwrap_or(u64::MAX)
}

impl Utc {
    pub fn from_unix_millis(ms: u64) -> Utc {
        let secs = ms / 1000;
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
        let year = yoe + era * 400 + i64::from(month <= 2);
        Utc {
            year,
            month,
            day,
            hour: (rem / 3600) as u32,
            minute: (rem % 3600 / 60) as u32,
            second: (rem % 60) as u32,
            millis: (ms % 1000) as u32,
        }
    }

    pub fn of(t: SystemTime) -> Utc {
        Utc::from_unix_millis(unix_millis(t))
    }

    /// `2026-12-18T10:22:33.123Z`
    pub fn iso(&self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            self.year, self.month, self.day, self.hour, self.minute, self.second, self.millis
        )
    }

    /// MS-DOS date and time for zip headers (local time is unknown here; UTC is close enough).
    pub fn dos(&self) -> (u16, u16) {
        let year = self.year.clamp(1980, 2107) as u16;
        let date = ((year - 1980) << 9) | ((self.month as u16) << 5) | self.day as u16;
        let time =
            ((self.hour as u16) << 11) | ((self.minute as u16) << 5) | (self.second as u16 / 2);
        (date, time)
    }
}

/// Current time as an ISO 8601 UTC string.
pub fn now_iso() -> String {
    Utc::of(SystemTime::now()).iso()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(Utc::from_unix_millis(0).iso(), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            Utc::from_unix_millis(951_782_400_000).iso(),
            "2000-02-29T00:00:00.000Z"
        );
        assert_eq!(
            Utc::from_unix_millis(1_797_589_353_123).iso(),
            "2026-12-18T10:22:33.123Z"
        );
    }

    #[test]
    fn dos_time() {
        let t = Utc::from_unix_millis(1_797_589_353_123);
        let (d, tm) = t.dos();
        assert_eq!(d >> 9, 46);
        assert_eq!((d >> 5) & 0xf, 12);
        assert_eq!(d & 0x1f, 18);
        assert_eq!(tm >> 11, 10);
        assert_eq!((tm >> 5) & 0x3f, 22);
        assert_eq!(tm & 0x1f, 16);
    }
}
