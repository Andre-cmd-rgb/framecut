//! The media browser's view model. The catalog (`library.rs`) fills it as clips are probed.

use std::path::PathBuf;
use std::sync::Arc;

use fc_core::{MediaId, Time};

/// A thumbnail in RGBA8, row by row without padding.
#[derive(Clone)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

impl std::fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Thumbnail({}x{})", self.width, self.height)
    }
}

/// One clip in the media browser.
#[derive(Debug, Clone)]
pub struct MediaItem {
    /// The project's ID for this source.
    pub id: MediaId,
    pub path: PathBuf,
    pub name: String,
    /// Unknown until the catalog has probed the file.
    pub duration: Option<Time>,
    /// Recording day, `YYYY-MM-DD`, used for grouping.
    pub day: String,
    /// For example "Camera proxy", "Proxy queued", "No proxy".
    pub proxy_status: String,
    pub thumbnail: Option<Thumbnail>,
}

/// Human label for a `YYYY-MM-DD` day: `Aug 5, 2026`. Other strings are shown as they are.
pub fn day_label(day: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = day.split('-').collect();
    if let [y, m, d] = parts.as_slice()
        && let (Ok(m), Ok(d)) = (m.parse::<usize>(), d.parse::<u32>())
        && (1..=12).contains(&m)
    {
        return format!("{} {d}, {y}", MONTHS[m - 1]);
    }
    day.to_string()
}

/// Indices of `items` grouped by day, days in order, items in their original order.
pub fn group_by_day(items: &[MediaItem]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match groups.iter_mut().find(|(d, _)| *d == item.day) {
            Some((_, v)) => v.push(i),
            None => groups.push((item.day.clone(), vec![i])),
        }
    }
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups
}

/// A marked source range on a media item, as exact times on the source.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Marks {
    pub mark_in: Option<Time>,
    pub mark_out: Option<Time>,
}

impl Marks {
    /// The range to append: marks if set, else the start or end of the clip. `None` if the
    /// range is empty or the clip's length is unknown and needed.
    pub fn range(&self, duration: Option<Time>) -> Option<(Time, Time)> {
        let start = self.mark_in.unwrap_or(Time::ZERO);
        let end = match (self.mark_out, duration) {
            (Some(out), _) => out,
            (None, Some(d)) => d,
            (None, None) => return None,
        };
        (end > start).then_some((start, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(day: &str, name: &str) -> MediaItem {
        MediaItem {
            id: MediaId(1),
            path: PathBuf::from(name),
            name: name.into(),
            duration: None,
            day: day.into(),
            proxy_status: String::new(),
            thumbnail: None,
        }
    }

    #[test]
    fn days() {
        assert_eq!(day_label("2026-08-05"), "Aug 5, 2026");
        assert_eq!(day_label("Unknown"), "Unknown");
    }

    #[test]
    fn grouping_keeps_order_within_a_day() {
        let items = [
            item("2026-08-05", "c"),
            item("2026-07-25", "a"),
            item("2026-08-05", "d"),
        ];
        let g = group_by_day(&items);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0], ("2026-07-25".to_string(), vec![1]));
        assert_eq!(g[1], ("2026-08-05".to_string(), vec![0, 2]));
    }

    #[test]
    fn marks_to_range() {
        let s = Time::from_secs_int;
        let m = Marks::default();
        assert_eq!(m.range(Some(s(10))), Some((s(0), s(10))));
        assert_eq!(m.range(None), None);
        let m = Marks {
            mark_in: Some(s(2)),
            mark_out: Some(s(5)),
        };
        assert_eq!(m.range(None), Some((s(2), s(5))));
        let backwards = Marks {
            mark_in: Some(s(5)),
            mark_out: Some(s(2)),
        };
        assert_eq!(backwards.range(Some(s(10))), None);
    }
}
