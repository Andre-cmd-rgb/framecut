//! Where a clip was recorded, from the ISO 6709 position cameras and phones write into a
//! file's tags, such as an iPhone's `+31.5085-009.7595+014.123/`.
//!
//! A position is read strictly, as Annex H of the standard writes it: a wrong place in a title
//! is worse than none. Anything else (another order, spaces, a missing sign, a string that was
//! cut off) reads as no position.

use std::collections::BTreeMap;

/// Tags holding an ISO 6709 position, best first: QuickTime's metadata key, and the name the
/// position in a movie's user data goes by.
pub const LOCATION_TAGS: &[&str] = &["com.apple.quicktime.location.ISO6709", "location"];

/// A point on the earth, in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Location {
    /// -90 to 90, north positive.
    pub latitude: f64,
    /// -180 to 180, east positive.
    pub longitude: f64,
}

impl Location {
    /// Reads `±DD.D±DDD.D/`, also with degrees and minutes (`±DDMM.M±DDDMM.M/`), degrees,
    /// minutes and seconds (`±DDMMSS.S±DDDMMSS.S/`), a height (`±H.H`) and the name of a
    /// coordinate reference system (`CRSWGS_84`) before the `/`. The height isn't kept.
    pub fn from_iso6709(text: &str) -> Option<Location> {
        let text = text.strip_suffix('/')?;
        let (latitude, rest) = angle(text, 2, 90.0)?;
        let (longitude, rest) = angle(rest, 3, 180.0)?;
        let rest = match signed(rest) {
            Some((_, _, rest)) => rest,
            None => rest,
        };
        let system = |name: &str| {
            let known = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '-' | '.');
            !name.is_empty() && name.chars().all(known)
        };
        (rest.is_empty() || rest.strip_prefix("CRS").is_some_and(system)).then_some(Location {
            latitude,
            longitude,
        })
    }

    /// Whether this is 0° N, 0° E exactly, as a camera that found no position writes it.
    fn is_unset(self) -> bool {
        self.latitude == 0.0 && self.longitude == 0.0
    }
}

/// A sign and an unsigned decimal number off the front of `text`: whether it is negative, its
/// digits with their point, and what follows.
fn signed(text: &str) -> Option<(bool, &str, &str)> {
    let negative = match text.as_bytes().first()? {
        b'+' => false,
        b'-' => true,
        _ => return None,
    };
    let text = &text[1..];
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let whole = digits(text);
    let fraction = match text[whole..].strip_prefix('.') {
        // A point has digits on both sides.
        Some(rest) => 1 + Some(digits(rest)).filter(|n| *n > 0)?,
        None => 0,
    };
    let (number, rest) = text.split_at(whole + fraction);
    (whole > 0).then_some((negative, number, rest))
}

/// An angle off the front of `text`, and what follows. Its first `degrees` digits are whole
/// degrees; two more are minutes and another two are seconds. The last of them may have a
/// fraction. `None` past `most` degrees.
fn angle(text: &str, degrees: usize, most: f64) -> Option<(f64, &str)> {
    let (negative, number, rest) = signed(text)?;
    let whole = number.find('.').unwrap_or(number.len());
    let sixty = |s: &str| s.parse::<f64>().ok().filter(|v| *v < 60.0);
    let value = match whole.checked_sub(degrees)? {
        0 => number.parse::<f64>().ok()?,
        2 => number[..degrees].parse::<f64>().ok()? + sixty(&number[degrees..])? / 60.0,
        4 => {
            let (minutes, seconds) = number[degrees..].split_at(2);
            number[..degrees].parse::<f64>().ok()?
                + sixty(minutes)? / 60.0
                + sixty(seconds)? / 3600.0
        }
        _ => return None,
    };
    (value <= most).then_some((if negative { -value } else { value }, rest))
}

/// Where a file with these tags was recorded.
pub fn recording_location(tags: &BTreeMap<String, String>) -> Option<Location> {
    LOCATION_TAGS
        .iter()
        .filter_map(|key| Location::from_iso6709(tags.get(*key)?))
        .find(|l| !l.is_unset())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn reads(text: &str, latitude: f64, longitude: f64) {
        let at = Location::from_iso6709(text).unwrap_or_else(|| panic!("{text} reads"));
        assert!((at.latitude - latitude).abs() < 1e-9, "{text}: {at:?}");
        assert!((at.longitude - longitude).abs() < 1e-9, "{text}: {at:?}");
    }

    #[test]
    fn positions_in_every_legal_form() {
        // As an iPhone writes it, with and without the height.
        reads("+31.5085-009.7595+014.123/", 31.5085, -9.7595);
        reads("+31.5085-009.7595/", 31.5085, -9.7595);
        reads("-33.8568+151.2153/", -33.8568, 151.2153);
        // Whole degrees, degrees and minutes, degrees, minutes and seconds.
        reads("+40-075/", 40.0, -75.0);
        reads("+4030-07515/", 40.5, -75.25);
        reads("+4030.6-07515.3/", 40.51, -75.255);
        reads("-403036-0751518/", -40.51, -75.255);
        reads("+403036.36-0751518.9+2.79/", 40.5101, -75.25525);
        // A height below the sea, and the reference system.
        reads("+31.5-035.5-430/", 31.5, -35.5);
        reads("+27.5916+086.5640+8850CRSWGS_84/", 27.5916, 86.564);
        reads("+27.5916+086.5640CRSWGS_84/", 27.5916, 86.564);
        // The ends of the ranges, and next to zero, where only the sign tells the side.
        reads("+90-180/", 90.0, -180.0);
        reads("-00.5-000.25/", -0.5, -0.25);
    }

    #[test]
    fn anything_else_is_no_position() {
        for text in [
            "",
            "/",
            "junk",
            // Cut off, or without its end.
            "+31.5085-009.7595",
            "+31.5085/",
            "+31.5085-/",
            // No signs, spaces, a comma, a point without digits.
            "31.5085-009.7595/",
            "+31.5085 -009.7595/",
            " +31.5085-009.7595/",
            "+31,5085-009,7595/",
            "+31.-009.7595/",
            "+.5-009.7595/",
            // Digits that fit no form.
            "+1.5-009.7595/",
            "+315-009.7595/",
            "+31.5085-09.7595/",
            "+31.5085-9.7595/",
            "+31.5085-00975951/",
            "+3130303-009.7595/",
            // Off the earth; minutes and seconds past 59.
            "+90.0001-009.7595/",
            "+31.5085-180.5/",
            "+3160-00930/",
            "+313060-0093000/",
            // Longitude first, words, something after the end.
            "-009.7595+31.5085/",
            "+31.5085-009.7595+NaN/",
            "+31.5085-009.7595+014.123junk/",
            "+31.5085-009.7595CRS/",
            "+31.5085-009.7595CRSWGS 84/",
            "+31.5085-009.7595//",
            "+31.5085-009.7595/ ",
            "+inf-009.7595/",
            "+1e-009.7595/",
            "+31.5085-009.7595+014.123+1/",
            "+٣١.5085-009.7595/",
        ] {
            assert_eq!(Location::from_iso6709(text), None, "{text:?}");
        }
    }

    #[test]
    fn the_best_tag_with_a_position_is_used() {
        let tags = |pairs: &[(&str, &str)]| {
            let owned = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string()));
            recording_location(&owned.collect()).map(|l| (l.latitude, l.longitude))
        };
        let (quicktime, user_data) = (LOCATION_TAGS[0], LOCATION_TAGS[1]);
        assert_eq!(
            tags(&[(user_data, "+10-020/"), (quicktime, "+31.5-009.5+014.123/")]),
            Some((31.5, -9.5))
        );
        assert_eq!(
            tags(&[(user_data, "+10-020/"), (quicktime, "junk")]),
            Some((10.0, -20.0))
        );
        // A camera without a fix.
        assert_eq!(tags(&[(quicktime, "+00.0000+000.0000+000.000/")]), None);
        assert_eq!(tags(&[("title", "+10-020/")]), None);
        assert_eq!(tags(&[]), None);
    }
}
