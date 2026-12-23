//! The media browser's view model. The catalog (`library.rs`) fills it as clips are probed.

use std::path::PathBuf;

use fc_catalog::IdentityDifference;
use fc_core::{FrameRate, MediaId, Rounding, Time};

/// Whether a source can be used, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SourceState {
    /// Read, and the file the project knows.
    #[default]
    Ready,
    /// Being read: its project was just opened, or it was just relinked.
    Checking,
    /// Nothing is at its path.
    Missing,
    /// Something is at its path, but it can't be read (why, in plain words).
    Unreadable(String),
    /// Another file is at its path. It is not used until the user says so.
    Changed(Vec<IdentityDifference>),
}

impl SourceState {
    /// Whether the user has to do something before the source can be used.
    pub fn is_offline(&self) -> bool {
        !matches!(self, SourceState::Ready | SourceState::Checking)
    }

    /// A word or two for the browser.
    pub fn label(&self) -> Option<&'static str> {
        Some(match self {
            SourceState::Ready => return None,
            SourceState::Checking => "Reading\u{2026}",
            SourceState::Missing => "Missing",
            SourceState::Unreadable(_) => "Can't be read",
            SourceState::Changed(_) => "File changed",
        })
    }

    /// What is wrong and what to do, for a source called `name`.
    pub fn explanation(&self, name: &str) -> Option<String> {
        Some(match self {
            SourceState::Ready | SourceState::Checking => return None,
            SourceState::Missing => {
                format!("{name} is not where it was. Relink it to its new place.")
            }
            SourceState::Unreadable(why) => format!("{name} can't be read: {why}"),
            SourceState::Changed(d) => format!(
                "Another file is where {name} was ({}). Framecut doesn't use it until you \
                 choose it or relink the original.",
                differences_text(d)
            ),
        })
    }
}

/// How a file differs from the source the project knows, in a few words.
pub fn differences_text(differences: &[IdentityDifference]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for d in differences {
        let part = match d {
            IdentityDifference::Duration { saved, found } => {
                let [was, is] = [*saved, *found].map(crate::timecode::short_duration);
                if was != is {
                    format!("{is} long instead of {was}")
                } else if found > saved {
                    "a little longer".to_string()
                } else {
                    "a little shorter".to_string()
                }
            }
            IdentityDifference::Streams { .. } => "other picture or sound".to_string(),
            IdentityDifference::CreationTime { .. } => "recorded at another time".to_string(),
            IdentityDifference::Size { .. } => "another size".to_string(),
            IdentityDifference::Content => "other content".to_string(),
        };
        if !parts.contains(&part) {
            parts.push(part);
        }
    }
    // Every other file has other content; a more telling difference says it better.
    if parts.len() > 1 {
        parts.retain(|p| p != "other content");
    }
    match parts.as_slice() {
        [] => "it could not be compared".to_string(),
        _ => parts.join(", "),
    }
}

/// How sure Framecut is about a clip's colors, when the user should know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorNote {
    /// No profile shows its colors right (HDR, an unknown wide gamut, a missing profile), or
    /// the user chose one anyway. Otherwise the profile is only a guess.
    pub unsupported: bool,
    /// A word or two for the browser: `HDR`, `Color assumed`.
    pub label: &'static str,
    /// What Framecut does with its colors and why.
    pub text: String,
}

/// A file that ends before it should, as a copy that was interrupted does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incomplete {
    /// How much of it can be used: while both its picture and its sound go on.
    pub until: Time,
    /// How long it should be, if the file says so.
    pub whole: Option<Time>,
    /// All of its pictures are there: only sound is missing.
    pub only_sound: bool,
    /// Nothing of its sound is there, so it is used without.
    pub no_sound: bool,
}

impl Incomplete {
    /// What the browser and an export say about it.
    pub fn explanation(&self, name: &str) -> String {
        let until = crate::timecode::short_duration(self.until);
        let whole = self.whole.map(crate::timecode::short_duration);
        let less = self.whole.is_some_and(|whole| self.until < whole);
        let mut what = match whole.filter(|w| less && *w != until) {
            _ if self.only_sound && self.no_sound => "its sound is missing".to_string(),
            Some(whole) if self.only_sound => {
                format!("its sound ends at {until}, so only that much of {whole} can be used")
            }
            None if self.only_sound => format!("its sound ends at {until}"),
            Some(whole) => format!("only the first {until} of {whole} are there"),
            None => format!("it breaks off at {until}"),
        };
        if self.no_sound && !self.only_sound {
            what.push_str(", without sound");
        }
        format!(
            "{name} is incomplete: {what}. A copy was probably interrupted. Copy the file again, \
             then relink it."
        )
    }
}

/// One clip in the media browser.
#[derive(Debug, Clone)]
pub struct MediaItem {
    /// The project's ID for this source.
    pub id: MediaId,
    pub path: PathBuf,
    pub name: String,
    /// Unknown until the catalog has probed the file. Of an [`incomplete`](Self::incomplete)
    /// one, what can be used.
    pub duration: Option<Time>,
    /// The file ends before it should.
    pub incomplete: Option<Incomplete>,
    /// Recording day, `YYYY-MM-DD`, used for grouping.
    pub day: String,
    /// For example "Camera proxy", "Proxy queued", "No proxy". Empty until it is known.
    pub proxy_status: String,
    pub state: SourceState,
    /// Music has sound and no picture; a drone clip may have a picture and no sound.
    pub has_video: bool,
    pub has_audio: bool,
    /// What the user should know about its colors.
    pub color: Option<ColorNote>,
}

impl MediaItem {
    /// A source nothing is known about yet but its file.
    pub fn new(id: MediaId, path: impl Into<PathBuf>) -> MediaItem {
        let path = path.into();
        MediaItem {
            id,
            name: crate::project_file::name_of(&path),
            path,
            duration: None,
            incomplete: None,
            day: UNKNOWN_DAY.into(),
            proxy_status: String::new(),
            state: SourceState::default(),
            has_video: true,
            has_audio: true,
            color: None,
        }
    }

    /// What is wrong with the file and what to do, if anything is.
    pub fn problem(&self) -> Option<String> {
        self.state
            .explanation(&self.name)
            .or_else(|| self.incomplete.as_ref().map(|i| i.explanation(&self.name)))
    }

    /// Whether it is known to be music or another recording without a picture.
    pub fn is_audio_only(&self) -> bool {
        self.has_audio && !self.has_video
    }

    /// The heading it stands under in the browser.
    fn group(&self) -> &str {
        match self.day.as_str() {
            UNKNOWN_DAY if self.state.is_offline() => OFFLINE_DAY,
            day => day,
        }
    }

    /// The browser's line under the name: `0:12 \u{b7} Camera proxy`, or what is wrong with it.
    pub fn detail(&self) -> String {
        let length = self
            .duration
            .map_or_else(|| "--:--".to_string(), crate::timecode::short_duration);
        let status = match (self.state.label(), &self.incomplete) {
            (Some(label), _) => label,
            (None, Some(_)) => INCOMPLETE,
            (None, None) => &self.proxy_status,
        };
        let mut text = length;
        if !status.is_empty() {
            text.push_str(" \u{b7} ");
            text.push_str(status);
        }
        if self.state == SourceState::Ready && self.has_video && !self.has_audio {
            text.push_str(" \u{b7} no sound");
        }
        text
    }
}

/// What the browser calls a file that ends before it should.
pub const INCOMPLETE: &str = "Incomplete file";

/// Sources that can't be used, so their recording day was never read: they come first.
const OFFLINE_DAY: &str = "!offline";
/// The group of clips whose recording day is not known, and the one of music and other sound
/// without a picture. Both sort after the days.
pub const UNKNOWN_DAY: &str = "Unknown";
pub const SOUND_DAY: &str = "~sound";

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
    match day {
        OFFLINE_DAY => "Missing or changed".to_string(),
        UNKNOWN_DAY => "No date".to_string(),
        SOUND_DAY => "Music and sound".to_string(),
        _ => day.to_string(),
    }
}

/// Indices of `items` grouped by day, days in order, items in their original order.
pub fn group_by_day(items: &[MediaItem]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        match groups.iter_mut().find(|(d, _)| d == item.group()) {
            Some((_, v)) => v.push(i),
            None => groups.push((item.group().to_string(), vec![i])),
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

    /// The marks on the nearest frames of `rate`, with at least one frame between them.
    pub fn on_frames(self, rate: FrameRate) -> Marks {
        let nearest = |t| rate.frame_at(t, Rounding::Nearest);
        let first = self.mark_in.map(nearest);
        let end = self.mark_out.map(nearest);
        let end = end.map(|end| end.max(first.unwrap_or(0) + 1));
        Marks {
            mark_in: first.map(|f| rate.time_of_frame(f)),
            mark_out: end.map(|f| rate.time_of_frame(f)),
        }
    }
}

/// How many frames of `rate` a marked range fills: the nearest number, at least one. Files
/// round their timestamps, so four pictures can measure a little less than four frames. Not
/// past `end_of_clip`.
pub fn whole_frames((start, end): (Time, Time), end_of_clip: Option<Time>, rate: FrameRate) -> i64 {
    let count = |rounding| rate.frame_at(end - start, rounding).max(1);
    let nearest = count(Rounding::Nearest);
    if end_of_clip.is_some_and(|e| start + rate.time_of_frame(nearest) > e) {
        count(Rounding::Down)
    } else {
        nearest
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{Rational, TimeBase};

    fn item(day: &str, name: &str) -> MediaItem {
        MediaItem {
            day: day.into(),
            ..MediaItem::new(MediaId(1), name)
        }
    }

    #[test]
    fn marks_move_to_the_frames_of_another_rate() {
        let (old, new) = (FrameRate::FPS_60, FrameRate::new(24_000, 1001));
        let marks = |a: Option<i64>, b: Option<i64>, rate: FrameRate| Marks {
            mark_in: a.map(|f| rate.time_of_frame(f)),
            mark_out: b.map(|f| rate.time_of_frame(f)),
        };
        assert_eq!(Marks::default().on_frames(new), Marks::default());
        let moved = marks(Some(600), Some(1203), old).on_frames(new);
        assert_eq!(moved, marks(Some(240), Some(481), new));
        // A frame of 60 is less than half of one of 24, but something stays marked.
        let one = marks(Some(600), Some(601), old).on_frames(new);
        assert_eq!(one, marks(Some(240), Some(241), new));
        assert_eq!(
            marks(None, Some(1), old).on_frames(new),
            marks(None, Some(1), new)
        );
        assert_eq!(
            marks(Some(600), None, old).on_frames(new),
            marks(Some(240), None, new)
        );
    }

    #[test]
    fn an_incomplete_file_says_what_is_left_of_it() {
        let mut m = item("2026-08-05", "IMG_0123.MOV");
        m.duration = Some(Time::from_secs_int(7));
        m.proxy_status = "No proxy".into();
        assert_eq!(m.problem(), None);
        let mut i = Incomplete {
            until: Time::from_secs_int(7),
            whole: Some(Time::from_secs_int(12)),
            only_sound: false,
            no_sound: false,
        };
        m.incomplete = Some(i);
        assert_eq!(m.detail(), "0:07 \u{b7} Incomplete file");
        assert_eq!(
            m.problem().unwrap(),
            "IMG_0123 is incomplete: only the first 0:07 of 0:12 are there. A copy was probably \
             interrupted. Copy the file again, then relink it."
        );
        let says = |i: Incomplete, what: &str| {
            let text = i.explanation("Song");
            let said = text.strip_prefix("Song is incomplete: ").unwrap();
            let said = said.strip_suffix(
                ". A copy was probably interrupted. Copy the file again, then relink it.",
            );
            assert_eq!(said, Some(what));
        };
        i.no_sound = true;
        says(i, "only the first 0:07 of 0:12 are there, without sound");
        i.only_sound = true;
        says(i, "its sound is missing");
        i.no_sound = false;
        says(
            i,
            "its sound ends at 0:07, so only that much of 0:12 can be used",
        );
        // Sound that goes on after the pictures takes nothing away.
        i.whole = Some(Time::from_secs_int(5));
        says(i, "its sound ends at 0:07");
        i.whole = None;
        says(i, "its sound ends at 0:07");
        i.only_sound = false;
        says(i, "it breaks off at 0:07");
        // A file that is gone has a more urgent problem.
        m.state = SourceState::Missing;
        assert!(m.problem().unwrap().contains("not where it was"));
        assert_eq!(m.detail(), "0:07 \u{b7} Missing");
    }

    #[test]
    fn days() {
        assert_eq!(day_label("2026-08-05"), "Aug 5, 2026");
        assert_eq!(day_label("Unknown"), "No date");
        // A file that is missing has no day because it wasn't read, and comes first.
        let gone = MediaItem {
            state: SourceState::Missing,
            ..item(UNKNOWN_DAY, "c")
        };
        let dated = MediaItem {
            state: SourceState::Missing,
            ..item("2026-08-05", "d")
        };
        let groups = group_by_day(&[item(UNKNOWN_DAY, "a"), item("2026-08-05", "b"), gone, dated]);
        let labels: Vec<_> = groups
            .iter()
            .map(|(d, i)| (day_label(d), i.len()))
            .collect();
        assert_eq!(
            labels,
            [
                ("Missing or changed".to_string(), 1),
                ("Aug 5, 2026".to_string(), 2),
                ("No date".to_string(), 1)
            ]
        );
    }

    #[test]
    fn details_say_what_matters_most() {
        let mut m = MediaItem {
            duration: Some(Time::from_secs_int(12)),
            proxy_status: "No proxy".into(),
            ..MediaItem::new(MediaId(1), "/trip/Coast.mov")
        };
        assert_eq!(m.name, "Coast");
        assert_eq!(m.detail(), "0:12 \u{b7} No proxy");
        m.has_audio = false;
        assert_eq!(m.detail(), "0:12 \u{b7} No proxy \u{b7} no sound");
        m.state = SourceState::Missing;
        assert_eq!(m.detail(), "0:12 \u{b7} Missing");
        assert!(m.state.is_offline() && !SourceState::Checking.is_offline());
        let unread = MediaItem::new(MediaId(2), "a.mov");
        assert_eq!(unread.detail(), "--:--");
    }

    #[test]
    fn differences_read_as_a_person_would_say_them() {
        let s = Time::from_secs_int;
        let size = IdentityDifference::Size { saved: 1, found: 2 };
        let length = IdentityDifference::Duration {
            saved: s(12),
            found: s(8),
        };
        assert_eq!(
            differences_text(&[size.clone(), length]),
            "another size, 0:08 long instead of 0:12"
        );
        let nearly = IdentityDifference::Duration {
            saved: s(3),
            found: s(3) + Time::from_seconds(fc_core::Rational::new(1, 300)),
        };
        assert_eq!(differences_text(&[nearly]), "a little longer");
        assert_eq!(
            differences_text(&[size, IdentityDifference::Content]),
            "another size"
        );
        assert_eq!(
            differences_text(&[IdentityDifference::Content]),
            "other content"
        );
        let state = SourceState::Changed(vec![IdentityDifference::Content]);
        let text = state.explanation("Coast").unwrap();
        assert!(text.starts_with("Another file is where Coast was (other content)."));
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

    #[test]
    fn every_picture_marked_becomes_a_frame() {
        // Pictures of a file whose clock can't say exactly when they start.
        for (rate, clock) in [
            (FrameRate::new(24_000, 1001), 90_000),
            (FrameRate::new(24_000, 1001), 600),
            (FrameRate::FPS_24, 1000),
            (FrameRate::new(60_000, 1001), 1000),
        ] {
            let base = TimeBase::new(1, clock);
            let shown = |i| {
                let ticks = rate.time_of_frame(i).to_ticks(base, Rounding::Nearest);
                Time::from_ticks(ticks, base)
            };
            for first in 0..50 {
                for n in 1..20 {
                    let range = (shown(first), shown(first + n));
                    assert_eq!(whole_frames(range, None, rate), n, "{n} from {first}");
                }
            }
        }
        // A last part of a frame is left out where the clip ends.
        let rate = FrameRate::FPS_24;
        let end = rate.time_of_frame(10) + rate.frame_duration().scale(Rational::new(3, 4));
        assert_eq!(whole_frames((Time::ZERO, end), Some(end), rate), 10);
        assert_eq!(whole_frames((Time::ZERO, end), None, rate), 11);
        let sliver = Time::from_ticks(1, TimeBase::new(1, 1000));
        assert_eq!(whole_frames((Time::ZERO, sliver), Some(sliver), rate), 1);
    }
}
