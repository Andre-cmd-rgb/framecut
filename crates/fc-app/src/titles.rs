//! Generator clips: what titles and solid colors are called, where a new one goes, and the
//! rules for filling a place-and-date title from the clip underneath. The inspector's Title
//! tab is in `ui/title_tab.rs`.

use fc_catalog::{CalendarDate, Location};
use fc_core::{ClipId, FrameRate, Rounding, Time, TrackId};
use fc_timeline::{Clip, Edit, Generator, MediaRef, Placement, Sequence, TrackKind};
use fc_titles::{FORMAT_VERSION, Template, TitleLine, TitleSpec};
use gpui::{Context, Window};

use crate::append::placed_at;
use crate::selection::TimelineSelection;
use crate::workspace::{InspectorTab, Page, ViewerMode, Workspace, one_step};

/// How long a new title and a new solid color last, in seconds.
const TITLE_SECONDS: i64 = 4;
const COLOR_SECONDS: i64 = 5;

/// A new solid color: a dark neutral, as a background for titles.
const NEW_COLOR: fc_titles::Color = fc_titles::Color::rgb(0x1a, 0x1a, 0x1a);

/// Characters of a clip's name on the timeline and in messages.
const NAME_CHARS: usize = 120;

/// The templates offered, in order.
pub const TEMPLATES: [Template; 3] = [
    Template::CenteredTitle,
    Template::LowerThird,
    Template::PlaceAndDate,
];

/// What is made here rather than from a file: a title of a template, or a solid color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Graphic {
    Title(Template),
    SolidColor,
}

impl Graphic {
    /// How long a new one lasts.
    pub fn seconds(&self) -> i64 {
        match self {
            Graphic::Title(_) => TITLE_SECONDS,
            Graphic::SolidColor => COLOR_SECONDS,
        }
    }
}

/// The track a new title or solid color goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Onto {
    /// The lowest with room (see [`free_track`]), or a new one when none has.
    Free,
    /// This one, whatever is there.
    Track(TrackId),
    /// A new one over all others.
    NewTrack,
}

/// What the inspector can do with a title clip.
#[derive(Debug, Clone, PartialEq)]
pub enum Title {
    Editable(Box<TitleSpec>),
    /// Made by a newer Framecut: kept as it is, not edited here.
    Newer,
    /// Its description is damaged; kept as it is.
    Unreadable,
}

/// The title a generator describes, or `None` for other generators.
pub fn read_title(generator: &Generator) -> Option<Title> {
    if !generator.is_title() {
        return None;
    }
    // The generator's version is the title format's; the description repeats it.
    let described = generator.params.get("version").and_then(|v| v.as_u64());
    if generator.version > FORMAT_VERSION || described.is_some_and(|v| v > FORMAT_VERSION.into()) {
        return Some(Title::Newer);
    }
    Some(match TitleSpec::from_value(generator.params.clone()) {
        Ok(spec) => Title::Editable(Box::new(spec)),
        Err(_) => Title::Unreadable,
    })
}

/// A clip's title, if it is one the inspector can edit.
pub fn editable_title(clip: &Clip) -> Option<TitleSpec> {
    match read_title(clip.generator.as_ref()?)? {
        Title::Editable(spec) => Some(*spec),
        Title::Newer | Title::Unreadable => None,
    }
}

/// The generator that stores `spec`.
pub fn title_generator(spec: &TitleSpec) -> Generator {
    Generator::title(FORMAT_VERSION, spec.to_value())
}

/// `Title`, `Lower third`, `Place and date`. A template from a newer build is drawn as a
/// centered title.
pub fn template_label(template: &Template) -> &'static str {
    match template {
        Template::CenteredTitle | Template::Unknown(_) => "Title",
        Template::LowerThird => "Lower third",
        Template::PlaceAndDate => "Place and date",
    }
}

/// What a generator clip is called: a title by its first line, a solid color by its value.
pub fn generator_name(generator: &Generator) -> String {
    if let Some(color) = solid_color(generator) {
        return format!("Color {}", hex(color));
    }
    if !generator.is_title() {
        return "Generator".into();
    }
    // Read without the format's checks: a title from a newer Framecut still has its name.
    let text = generator
        .params
        .pointer("/lines/0/text")
        .and_then(|t| t.as_str())
        .unwrap_or_default();
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        let template = generator.params.get("template").and_then(|t| t.as_str());
        return template_label(&template.map(Template::from_name).unwrap_or_default()).into();
    }
    words.join(" ").chars().take(NAME_CHARS).collect()
}

/// A solid color generator's color in 8 bits a channel, as titles and color fields have it.
pub fn solid_color(generator: &Generator) -> Option<fc_titles::Color> {
    let [r, g, b] = generator
        .solid_rgb()?
        .map(|c| (c * 255.0).round().clamp(0.0, 255.0) as u8);
    Some(fc_titles::Color::rgb(r, g, b))
}

/// The generator for a solid `color`.
pub fn solid_generator(color: fc_titles::Color) -> Generator {
    Generator::solid_color([color.r, color.g, color.b].map(|c| f64::from(c) / 255.0))
}

/// `#1A1A1A`: colors as the UI writes them.
pub fn hex(color: fc_titles::Color) -> String {
    color.to_hex().to_uppercase()
}

/// The lowest video track above V1 with room over `[at, at + duration)`. Locked and hidden
/// tracks are passed over: a clip can't be put on the one and wouldn't be seen on the other.
pub fn free_track(seq: &Sequence, at: Time, duration: Time) -> Option<TrackId> {
    let end = at.checked_add(duration).ok()?;
    seq.tracks_of(TrackKind::Video)
        .skip(1)
        .find(|t| {
            let flags = t.flags();
            let first_after = t.clips().partition_point(|c| c.timeline_end() <= at);
            !flags.locked
                && !flags.muted
                && t.clips()
                    .get(first_after)
                    .is_none_or(|c| c.timeline_start >= end)
        })
        .map(|t| t.id())
}

/// `seconds` in whole frames of `rate`.
pub fn whole_frames(rate: FrameRate, seconds: i64) -> Time {
    let frames = rate.frame_at(Time::from_secs_int(seconds), Rounding::Nearest);
    rate.time_of_frame(frames.max(1))
}

/// Places `generator` at `at` for `duration`, over what is there. One undo step, also when it
/// needs a new track.
pub fn placement(
    seq: &Sequence,
    onto: Onto,
    at: Time,
    generator: Generator,
    duration: Time,
) -> Edit {
    let placement = Placement::Overwrite(at);
    let track = match onto {
        Onto::Free => free_track(seq, at, duration),
        Onto::Track(track) => Some(track),
        Onto::NewTrack => None,
    };
    match track {
        Some(track) => Edit::PlaceGenerator {
            tracks: vec![track],
            placement,
            generator,
            duration,
        },
        None => Edit::PlaceGeneratorOnNewTrack {
            index: None,
            placement,
            generator,
            duration,
        },
    }
}

/// [`placement`] for `seconds`. As the first clip on the timeline it also gives it `new_rate`,
/// that of the footage, in the same undo step, which moves the titles that are there: `media`
/// are the project's.
fn placed(
    seq: &Sequence,
    media: &[MediaRef],
    new_rate: Option<FrameRate>,
    onto: Onto,
    at: Time,
    generator: Generator,
    seconds: i64,
) -> Option<Edit> {
    let rate = new_rate.unwrap_or(seq.frame_rate());
    let at = placed_at(at, rate, new_rate);
    let first = new_rate.map(|rate| Edit::SetFrameRate { rate });
    // One that can't move is refused with the edit, which says why.
    let moved = new_rate.and_then(|rate| seq.at_frame_rate(rate, media).ok());
    let seq = moved.as_ref().unwrap_or(seq);
    let clip = placement(seq, onto, at, generator, whole_frames(rate, seconds));
    one_step(first.into_iter().chain([clip]).collect())
}

/// The frame to look at to see the title `clip` while its text is typed, with the playhead at
/// `now`: `now` where the title shows there at half its strength or more, else its first frame
/// at its full strength. A title that fades in doesn't show on the frame it starts on.
fn frame_showing(clip: &Clip, spec: &TitleSpec, now: Time, rate: FrameRate) -> Time {
    let opacity = |t: Time| spec.opacity_at(t - clip.timeline_start, clip.duration);
    if clip.contains(now) && opacity(now) >= 0.5 {
        return now;
    }
    let frame = |t| rate.frame_at(t, Rounding::Nearest);
    let mut best = (clip.timeline_start, 0.0);
    for f in frame(clip.timeline_start)..frame(clip.timeline_end()) {
        let t = rate.time_of_frame(f);
        let shown = opacity(t);
        if shown > best.1 {
            best = (t, shown);
        }
        if shown >= 1.0 {
            break;
        }
    }
    best.0
}

/// Where the playhead goes from `now` before the text of `clip` is typed; `None` when it can
/// stay, or `clip` is no title the inspector can edit.
fn frame_to_type_on(seq: &Sequence, clip: ClipId, now: Time) -> Option<Time> {
    let title = seq.clip(clip)?;
    let to = frame_showing(title, &editable_title(title)?, now, seq.frame_rate());
    (to != now).then_some(to)
}

/// The clip a title at `at` sits over: the topmost one from a file, below the track `title`
/// (all tracks for a title not placed yet), on a track that is shown.
pub fn clip_under(seq: &Sequence, title: Option<TrackId>, at: Time) -> Option<&Clip> {
    let below: Vec<_> = seq
        .tracks_of(TrackKind::Video)
        .take_while(|t| Some(t.id()) != title)
        .collect();
    below
        .into_iter()
        .rev()
        .filter(|t| !t.flags().muted)
        .filter_map(|t| t.clip_at(at))
        .find(|c| !c.is_generator())
}

/// `10 June 2026`, as a place-and-date title shows a day.
pub fn date_text(date: CalendarDate) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    let month = MONTHS[usize::from(date.month().clamp(1, 12)) - 1];
    format!("{} {month} {}", date.day(), date.year())
}

/// `31.51° N, 9.76° W`: a position to about a kilometer, for a place without a name yet.
pub fn coordinates_text(at: Location) -> String {
    let angle = |degrees: f64, positive, negative| {
        let hundredths = (degrees * 100.0).round();
        let side = if hundredths < 0.0 { negative } else { positive };
        format!("{:.2}\u{b0} {side}", hundredths.abs() / 100.0)
    };
    let (ns, ew) = (angle(at.latitude, 'N', 'S'), angle(at.longitude, 'E', 'W'));
    format!("{ns}, {ew}")
}

/// The place written on another place-and-date title whose clip was recorded on `date`: the
/// title added last, when several say something. `date_of` is a clip's recording day.
pub fn place_on_day(
    sequences: &[Sequence],
    date: CalendarDate,
    except: Option<ClipId>,
    date_of: impl Fn(&Clip) -> Option<CalendarDate>,
) -> Option<String> {
    sequences
        .iter()
        .flat_map(|seq| seq.tracks_of(TrackKind::Video).map(move |t| (seq, t)))
        .flat_map(|(seq, t)| t.clips().iter().map(move |c| (seq, t.id(), c)))
        .filter(|(_, _, c)| Some(c.id) != except)
        .filter_map(|(seq, track, c)| {
            let spec = editable_title(c).filter(|s| s.template == Template::PlaceAndDate)?;
            let place = spec.lines.first()?.text.trim().to_string();
            let under = clip_under(seq, Some(track), c.timeline_start)?;
            (!place.is_empty() && date_of(under) == Some(date)).then_some((c.id, place))
        })
        .max_by_key(|(id, _)| *id)
        .map(|(_, place)| place)
}

/// What a place-and-date title takes from the clip underneath.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Fill {
    pub place: Option<String>,
    pub date: Option<String>,
}

/// Fills the place and the date of `spec`, replacing a line only while it is empty or still
/// says what the last fill wrote. The date follows the clip underneath, also when that has
/// none; a place stays until there is another to suggest. Returns whether anything changed.
pub fn refill(spec: &mut TitleSpec, fill: &Fill) -> bool {
    let before = spec.clone();
    if spec.lines.len() < 2 {
        spec.lines.resize_with(2, TitleLine::default);
    }
    let ours =
        |line: &TitleLine| line.text.trim().is_empty() || line.filled.as_ref() == Some(&line.text);
    let write = |line: &mut TitleLine, text: Option<&String>| {
        line.text = text.cloned().unwrap_or_default();
        line.filled = text.cloned();
    };
    if fill.place.is_some() && ours(&spec.lines[0]) {
        write(&mut spec.lines[0], fill.place.as_ref());
    }
    if ours(&spec.lines[1]) {
        write(&mut spec.lines[1], fill.date.as_ref());
    }
    // Lines added only to be filled go again when there was nothing to fill them with.
    while spec.lines.len() > before.lines.len()
        && spec.lines.last().is_some_and(|l| l.text.is_empty())
    {
        spec.lines.pop();
    }
    *spec != before
}

/// A new title of `template` with its starting text.
pub fn new_title(template: Template, fill: &Fill) -> TitleSpec {
    match template {
        Template::LowerThird => TitleSpec::new(template, ["Name", "Role"]),
        Template::PlaceAndDate => {
            let mut spec = TitleSpec::new(template, ["", ""]);
            refill(&mut spec, fill);
            spec
        }
        Template::CenteredTitle | Template::Unknown(_) => TitleSpec::new(template, ["Title"]),
    }
}

impl Workspace {
    /// The day the clip's media was recorded, when the catalog knows it.
    fn recording_date(&self, clip: &Clip) -> Option<CalendarDate> {
        self.library.catalog.get(clip.media)?.recording_date()
    }

    /// What the clip under a title at `at` on `track` (`None`: a new top track) fills into
    /// it. `title` is the title's own clip, once it is placed.
    pub fn title_fill(&self, title: Option<ClipId>, track: Option<TrackId>, at: Time) -> Fill {
        let under = clip_under(self.sequence(), track, at);
        let Some(date) = under.and_then(|c| self.recording_date(c)) else {
            return Fill::default();
        };
        Fill {
            place: place_on_day(self.project.sequences(), date, title, |c| {
                self.recording_date(c)
            }),
            date: Some(date_text(date)),
        }
    }

    /// The edit that puts a new `what` at `at`, one undo step, and the rate it gives an empty
    /// timeline with the clip that is from (see [`placed`]). A title starts with its text.
    pub(crate) fn graphic_edit(
        &self,
        what: &Graphic,
        onto: Onto,
        at: Time,
    ) -> Option<(Edit, Option<(FrameRate, String)>)> {
        let seq = self.sequence();
        let generator = match what {
            Graphic::SolidColor => solid_generator(NEW_COLOR),
            Graphic::Title(template) => {
                let length = whole_frames(seq.frame_rate(), what.seconds());
                let track = match onto {
                    Onto::Free => free_track(seq, at, length),
                    Onto::Track(track) => Some(track),
                    Onto::NewTrack => None,
                };
                let fill = self.title_fill(None, track, at);
                title_generator(&new_title(template.clone(), &fill))
            }
        };
        let first = self.rate_from_first(&[]);
        let new_rate = first.as_ref().map(|(rate, _)| *rate);
        let media = self.project.media();
        let edit = placed(seq, media, new_rate, onto, at, generator, what.seconds())?;
        Some((edit, first))
    }

    /// Adds a new `what`, selects it and shows it in the inspector, a title with its text
    /// ready to be typed. Returns whether the project took it.
    pub(crate) fn add_graphic(
        &mut self,
        what: &Graphic,
        onto: Onto,
        at: Time,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((edit, first)) = self.graphic_edit(what, onto, at) else {
            return false;
        };
        let added = self.apply_edit(edit, cx);
        let Some(clip) = added.and_then(|created| created.clips.first().copied()) else {
            return false;
        };
        if let Some((rate, like)) = first {
            let rate = crate::timecode::rate_label(rate);
            self.show_message(
                format!("The timeline is {rate} now, like {like}"),
                false,
                cx,
            );
            // The playhead was on the old rate's frames: it stays on the clip's first.
            if let Some(start) = self.sequence().clip(clip).map(|c| c.timeline_start) {
                self.seek_timeline(start, cx);
            }
        }
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        self.selection = TimelineSelection::clips_from(vec![clip]);
        if !self.layout.inspector_open {
            self.layout.inspector_open = true;
            self.save_settings();
        }
        match what {
            Graphic::Title(_) => {
                self.inspector_tab = InspectorTab::Title;
                self.title.focus_text();
                self.show_typed_title(clip, cx);
            }
            Graphic::SolidColor => self.inspector_tab = InspectorTab::Cut,
        }
        cx.notify();
        true
    }

    /// Stops on a frame that shows the title `clip`, a new one or one whose text field was
    /// clicked or tabbed into, so that its text isn't typed unseen.
    pub(crate) fn show_typed_title(&mut self, clip: ClipId, cx: &mut Context<Self>) {
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        self.timeline_transport.pause();
        let now = self.live_time(ViewerMode::Timeline);
        if let Some(to) = frame_to_type_on(self.sequence(), clip, now) {
            self.seek_timeline(to, cx);
            self.reveal_playhead();
        }
    }

    /// Adds a new `what` at the playhead and shows it on the Edit page.
    fn add_at_playhead(&mut self, what: Graphic, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.live_time(ViewerMode::Timeline);
        if self.add_graphic(&what, Onto::Free, at, cx) {
            self.set_page(Page::Edit, window, cx);
        }
    }

    pub fn add_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_at_playhead(Graphic::Title(Template::CenteredTitle), window, cx);
    }

    pub fn add_lower_third(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_at_playhead(Graphic::Title(Template::LowerThird), window, cx);
    }

    pub fn add_place_and_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_at_playhead(Graphic::Title(Template::PlaceAndDate), window, cx);
    }

    pub fn add_solid_color(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_at_playhead(Graphic::SolidColor, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, MediaId, Rational};
    use fc_timeline::{Edge, NO_MEDIA, NewClip, Project, TrackFlags};
    use serde_json::json;

    fn secs(s: i64) -> Time {
        Time::from_secs_int(s)
    }

    /// One 10 s shot on V1 at the start of an empty timeline.
    fn project() -> (Project, TrackId, MediaId) {
        let mut project = Project::new();
        let media = project.add_media("a/A001.mov");
        project.add_sequence("Main", FrameRate::FPS_24);
        let v1 = project
            .apply(
                0,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        append(&mut project, v1, media, 10);
        (project, v1, media)
    }

    fn append(project: &mut Project, track: TrackId, media: MediaId, seconds: i64) -> ClipId {
        project
            .apply(
                0,
                Edit::Append {
                    tracks: vec![track],
                    clip: NewClip::new(media, Time::ZERO, secs(seconds)),
                },
            )
            .unwrap()
            .clips[0]
    }

    fn add(project: &mut Project, at: i64, spec: &TitleSpec) -> ClipId {
        let edit = placement(
            project.sequence(0).unwrap(),
            Onto::Free,
            secs(at),
            title_generator(spec),
            secs(4),
        );
        project.apply(0, edit).unwrap().clips[0]
    }

    fn title(text: &str) -> TitleSpec {
        TitleSpec::new(Template::CenteredTitle, [text])
    }

    fn video_tracks(project: &Project) -> usize {
        project
            .sequence(0)
            .unwrap()
            .tracks_of(TrackKind::Video)
            .count()
    }

    /// A title dropped away from the playhead, or added on it, where it starts to fade in, was
    /// typed without being seen.
    #[test]
    fn a_title_is_seen_while_its_text_is_typed() {
        let rate = FrameRate::FPS_24;
        let (mut project, ..) = project();
        let spec = title("Fes");
        let clip = add(&mut project, 2, &spec);
        let clip = project.sequence(0).unwrap().clip(clip).unwrap();
        let frame = |f| rate.time_of_frame(f);
        let at = |now| frame_showing(clip, &spec, now, rate);
        // From 2 s to 6 s, with fades of half a second: elsewhere, on its first frame, on the
        // last ones and right behind it.
        for now in [0, 47, 48, 53, 143, 144, 1000] {
            assert_eq!(at(frame(now)), frame(60), "{now}");
            assert_eq!(spec.opacity_at(at(frame(now)) - secs(2), secs(4)), 1.0);
        }
        for now in [54, 60, 100, 132] {
            assert_eq!(at(frame(now)), frame(now), "{now}");
        }
        // On the frames of a rate that half a second isn't a whole number of.
        let rate = FrameRate::new(30000, 1001);
        let shown = frame_showing(clip, &spec, Time::ZERO, rate);
        assert_eq!(
            rate.time_of_frame(rate.frame_at(shown, Rounding::Nearest)),
            shown
        );
        assert_eq!(spec.opacity_at(shown - secs(2), secs(4)), 1.0);
        // Too short to come up all the way: where its fades cross.
        let mut short = clip.clone();
        short.duration = frame(12);
        assert_eq!(
            frame_showing(&short, &spec, Time::ZERO, FrameRate::FPS_24),
            frame(54)
        );
        // Without fades, its first frame.
        let mut hard = spec.clone();
        (hard.fade_in, hard.fade_out) = (Time::ZERO, Time::ZERO);
        let shown = frame_showing(clip, &hard, Time::ZERO, FrameRate::FPS_24);
        assert_eq!(shown, secs(2));
    }

    /// The text of a title that was there before is typed with it on screen too; nothing moves
    /// for one that shows already, or for a clip without text.
    #[test]
    fn the_playhead_goes_to_a_title_that_does_not_show() {
        let frame = |f| FrameRate::FPS_24.time_of_frame(f);
        let (mut project, ..) = project();
        let first = add(&mut project, 2, &title("Fes"));
        let second = add(&mut project, 20, &title("Marrakesh"));
        let seq = project.sequence(0).unwrap();
        let to = |clip, now| frame_to_type_on(seq, clip, frame(now));
        assert_eq!(to(first, 0), Some(frame(60)));
        assert_eq!(
            to(first, 500),
            Some(frame(60)),
            "the other title shows there"
        );
        assert_eq!(to(second, 500), None);
        assert_eq!(to(first, 100), None);
        let shot = seq
            .tracks()
            .flat_map(|t| t.clips())
            .find(|c| !c.is_generator());
        assert_eq!(to(shot.unwrap().id, 100_000), None);
    }

    #[test]
    fn coordinates_name_their_sides() {
        let text = |latitude, longitude| {
            coordinates_text(Location {
                latitude,
                longitude,
            })
        };
        assert_eq!(text(31.5085, -9.7595), "31.51\u{b0} N, 9.76\u{b0} W");
        assert_eq!(text(-33.8568, 151.2153), "33.86\u{b0} S, 151.22\u{b0} E");
        // What rounds to zero is on no side of it, not on the negative one.
        assert_eq!(text(-0.001, -0.004), "0.00\u{b0} N, 0.00\u{b0} E");
    }

    #[test]
    fn names_say_what_a_generator_shows() {
        let name = |g: &Generator| generator_name(g);
        assert_eq!(name(&title_generator(&title("Morocco"))), "Morocco");
        assert_eq!(
            name(&title_generator(&title(" Two\nlines  of text\n"))),
            "Two lines of text"
        );
        for (template, label) in TEMPLATES
            .iter()
            .zip(["Title", "Lower third", "Place and date"])
        {
            let empty = TitleSpec::new(template.clone(), [" \n"]);
            assert_eq!(name(&title_generator(&empty)), label);
            let none = TitleSpec::new(template.clone(), Vec::<String>::new());
            assert_eq!(name(&title_generator(&none)), label);
        }
        assert_eq!(
            name(&Generator::solid_color([0.1, 0.5, 1.0])),
            "Color #1A80FF"
        );
        // A title from a newer build keeps its name; a long text stays a name.
        let newer = Generator::title(
            FORMAT_VERSION + 1,
            json!({"version": FORMAT_VERSION + 1, "lines": [{"text": "Fin"}]}),
        );
        assert_eq!(name(&newer), "Fin");
        assert_eq!(
            name(&title_generator(&title(&"é".repeat(5000))))
                .chars()
                .count(),
            NAME_CHARS
        );
        assert_eq!(name(&Generator::new("sparkles", 1, json!({}))), "Generator");
        assert_eq!(name(&Generator::title(1, json!(null))), "Title");
    }

    #[test]
    fn titles_from_a_newer_build_are_not_read_as_ours() {
        let ours = title("Morocco");
        assert_eq!(
            read_title(&title_generator(&ours)),
            Some(Title::Editable(Box::new(ours.clone())))
        );
        let mut newer = title_generator(&ours);
        newer.version = FORMAT_VERSION + 1;
        assert_eq!(read_title(&newer), Some(Title::Newer));
        let mut params = ours.to_value();
        params["version"] = json!(FORMAT_VERSION + 1);
        assert_eq!(
            read_title(&Generator::title(FORMAT_VERSION, params)),
            Some(Title::Newer)
        );
        assert_eq!(
            read_title(&Generator::title(1, json!({"lines": 5}))),
            Some(Title::Unreadable)
        );
        assert_eq!(read_title(&Generator::solid_color([0.0; 3])), None);
    }

    /// A title goes on the lowest track above V1 with room, else on a new top track, and
    /// either way undoing once takes it away again.
    #[test]
    fn a_new_title_takes_the_lowest_free_track_above_v1() {
        let (mut project, v1, _) = project();
        let track_of = |p: &Project, id| p.sequence(0).unwrap().track_of(id).unwrap().id();

        let first = add(&mut project, 2, &title("One"));
        assert_eq!(video_tracks(&project), 2, "V1 is taken: a new track");
        let v2 = track_of(&project, first);
        assert_ne!(v2, v1);
        project.undo();
        assert_eq!(video_tracks(&project), 1, "undone in one step");
        project.redo();

        // Right after the first one ends there is room on V2 again; half over it there isn't.
        let after = add(&mut project, 6, &title("Two"));
        assert_eq!(track_of(&project, after), v2);
        let over = add(&mut project, 4, &title("Three"));
        assert_eq!(video_tracks(&project), 3);
        let v3 = track_of(&project, over);
        assert_ne!(v3, v2);

        // Locked and hidden tracks are passed over.
        let seq = project.sequence(0).unwrap();
        assert_eq!(free_track(seq, secs(20), secs(4)), Some(v2));
        for flags in [
            TrackFlags {
                locked: true,
                ..TrackFlags::default()
            },
            TrackFlags {
                muted: true,
                ..TrackFlags::default()
            },
        ] {
            project
                .apply(0, Edit::SetTrackFlags { track: v2, flags })
                .unwrap();
            let seq = project.sequence(0).unwrap();
            assert_eq!(free_track(seq, secs(20), secs(4)), Some(v3));
        }
    }

    #[test]
    fn new_clips_last_whole_frames() {
        // 4 s is 119.88 frames.
        assert_eq!(
            whole_frames(FrameRate::new(30000, 1001), 4),
            Time::from_seconds(Rational::new(120 * 1001, 30000))
        );
    }

    #[test]
    fn a_dropped_title_goes_where_it_was_dropped() {
        let (mut project, v1, _) = project();
        let put = |project: &mut Project, onto, at| {
            let seq = project.sequence(0).unwrap();
            let edit = placement(seq, onto, secs(at), title_generator(&title("A")), secs(4));
            project.apply(0, edit).unwrap().clips[0]
        };
        let track = |project: &Project, clip| {
            let seq = project.sequence(0).unwrap();
            seq.track_of(clip).unwrap().id()
        };
        // On the footage, which gives way, though a new track would have room.
        let a = put(&mut project, Onto::Track(v1), 2);
        assert_eq!(track(&project, a), v1);
        assert_eq!(video_tracks(&project), 1);
        let seq = project.sequence(0).unwrap();
        assert_eq!(seq.track(v1).unwrap().clips().len(), 3);
        // On a new track over all others, though the one below has room; one undo step.
        let b = put(&mut project, Onto::NewTrack, 0);
        let c = put(&mut project, Onto::NewTrack, 5);
        assert_eq!(video_tracks(&project), 3);
        let seq = project.sequence(0).unwrap();
        let top = seq.tracks_of(TrackKind::Video).last().unwrap().id();
        assert_eq!(track(&project, c), top);
        assert_ne!(track(&project, b), top);
        assert!(project.undo());
        assert_eq!(video_tracks(&project), 2);
    }

    /// A film that starts with a title card is timed like its footage from the start.
    #[test]
    fn a_title_placed_first_takes_the_rate_of_the_footage() {
        let ntsc = FrameRate::new(24000, 1001);
        let mut project = Project::new();
        let main = project.add_sequence("Main", FrameRate::FPS_24);
        let seq = project.sequence(main).unwrap();
        let card = title_generator(&new_title(Template::CenteredTitle, &Fill::default()));
        let edit = placed(seq, &[], Some(ntsc), Onto::Free, secs(1), card.clone(), 4).unwrap();
        let made = project.apply(main, edit).unwrap();
        let seq = project.sequence(main).unwrap();
        assert_eq!(seq.frame_rate(), ntsc);
        let clip = seq.clip(made.clips[0]).unwrap();
        // On its frames.
        assert_eq!(clip.timeline_start, ntsc.time_of_frame(24));
        assert_eq!(clip.duration, ntsc.time_of_frame(96));
        assert_eq!(project.undo_label(), Some("Add title"));
        // The next one keeps it.
        let seq = project.sequence(main).unwrap();
        let edit = placed(seq, &[], None, Onto::Free, secs(0), card, 1).unwrap();
        assert!(!matches!(edit, Edit::Batch { .. }));
        assert!(project.undo() && project.undo_label().is_none());
        assert_eq!(
            project.sequence(main).unwrap().frame_rate(),
            FrameRate::FPS_24
        );
    }

    /// Between two titles made before there was footage, a third fits as it did at their rate.
    #[test]
    fn a_title_that_changes_the_rate_goes_between_the_ones_that_move() {
        let (old, new) = (FrameRate::FPS_24, FrameRate::new(30_000, 1001));
        for gap in 90..102 {
            // With an empty track above V1 for them.
            let (mut project, main) = (crate::demo::empty(), 0);
            assert_eq!(project.sequence(main).unwrap().frame_rate(), old);
            let card = || title_generator(&new_title(Template::CenteredTitle, &Fill::default()));
            let add = |p: &mut Project, rate, at, seconds| {
                let edit = placed(
                    p.sequence(main).unwrap(),
                    &[],
                    rate,
                    Onto::Free,
                    at,
                    card(),
                    seconds,
                );
                p.apply(main, edit.unwrap()).unwrap().clips[0]
            };
            let end = old.time_of_frame(gap);
            let first = add(&mut project, None, secs(0), 4);
            let trim = Edit::Trim {
                clip: first,
                edge: Edge::Out,
                delta: end - secs(4),
                with_linked: false,
            };
            project.apply(main, trim).unwrap();
            let last = add(&mut project, None, end + secs(4), 4);
            let moved = project.sequence(main).unwrap().at_frame_rate(new, &[]);
            let moved = moved.unwrap();
            let middle = add(&mut project, Some(new), end, 4);
            let seq = project.sequence(main).unwrap();
            let clip = |id| seq.clip(id).unwrap();
            assert_eq!(seq.clip(last), moved.clip(last), "{gap}: whole");
            let track = seq.track_of(first).unwrap().id();
            let fits = clip(middle).timeline_end() <= clip(last).timeline_start;
            assert_eq!(seq.track_of(middle).unwrap().id() == track, fits, "{gap}");
            assert_eq!(clip(middle).timeline_start, clip(first).timeline_end());
        }
    }

    #[test]
    fn the_clip_under_a_title_is_the_top_file_below_it() {
        let (mut project, v1, media) = project();
        let id = add(&mut project, 2, &title("One"));
        let seq = project.sequence(0).unwrap();
        let shot = seq.track(v1).unwrap().clips()[0].id;
        let v2 = seq.track_of(id).unwrap().id();
        assert_eq!(clip_under(seq, Some(v2), secs(2)).unwrap().id, shot);
        // A title not placed yet: the title in the way is not a source.
        assert_eq!(clip_under(seq, None, secs(2)).unwrap().id, shot);
        assert_eq!(clip_under(seq, Some(v2), secs(12)), None);
        // A shot above the title is not under it.
        let v3 = project
            .apply(
                0,
                Edit::AddTrack {
                    kind: TrackKind::Video,
                    index: None,
                },
            )
            .unwrap()
            .track
            .unwrap();
        let top = append(&mut project, v3, media, 10);
        let seq = project.sequence(0).unwrap();
        assert_eq!(clip_under(seq, Some(v2), secs(2)).unwrap().id, shot);
        assert_eq!(clip_under(seq, None, secs(2)).unwrap().id, top);
    }

    #[test]
    fn dates_are_written_out() {
        let d = |y, m, d| date_text(CalendarDate::new(y, m, d).unwrap());
        assert_eq!(d(2026, 6, 10), "10 June 2026");
        assert_eq!(d(2024, 12, 1), "1 December 2024");
        assert_eq!(d(2024, 1, 31), "31 January 2024");
    }

    #[test]
    fn the_place_comes_from_a_title_on_the_same_day() {
        let (mut project, v1, first) = project();
        let second = project.add_media("a/A002.mov");
        append(&mut project, v1, second, 10); // 10..20 s
        let day = CalendarDate::new(2026, 6, 10).unwrap();
        let next = CalendarDate::new(2026, 6, 11).unwrap();
        let date_of = |c: &Clip| {
            assert_ne!(c.media, NO_MEDIA);
            Some(if c.media == first { day } else { next })
        };
        let place = |text: &str| TitleSpec::new(Template::PlaceAndDate, [text, ""]);
        add(&mut project, 0, &place("Essaouira"));
        let other_day = add(&mut project, 12, &place("Marrakech"));
        // Neither a centered title nor an empty place says where a day was.
        add(&mut project, 5, &title("Chapter one"));
        let find = |p: &Project, date, except| place_on_day(p.sequences(), date, except, date_of);
        assert_eq!(find(&project, day, None).as_deref(), Some("Essaouira"));
        assert_eq!(find(&project, next, None).as_deref(), Some("Marrakech"));
        assert_eq!(find(&project, next, Some(other_day)), None);
        // The title added last wins.
        add(&mut project, 5, &place("  Agadir "));
        assert_eq!(find(&project, day, None).as_deref(), Some("Agadir"));
    }

    /// Filling again follows the clip underneath but never touches what the user wrote.
    #[test]
    fn filling_again_keeps_what_the_user_wrote() {
        let fill = |place: Option<&str>, date: Option<&str>| Fill {
            place: place.map(Into::into),
            date: date.map(Into::into),
        };
        let text =
            |s: &TitleSpec| -> Vec<String> { s.lines.iter().map(|l| l.text.clone()).collect() };
        let mut spec = new_title(Template::PlaceAndDate, &fill(None, Some("10 June 2026")));
        assert_eq!(text(&spec), ["", "10 June 2026"]);
        // Nothing new: nothing changes, so nothing goes into the history.
        assert!(!refill(&mut spec, &fill(None, Some("10 June 2026"))));

        // Moved over a clip from another day whose place is known.
        assert!(refill(
            &mut spec,
            &fill(Some("Agadir"), Some("12 June 2026"))
        ));
        assert_eq!(text(&spec), ["Agadir", "12 June 2026"]);
        // Over a clip without a date: the date of another day would be wrong, a place stays.
        assert!(refill(&mut spec, &fill(None, None)));
        assert_eq!(text(&spec), ["Agadir", ""]);

        // What the user typed stays, also when it once was filled.
        spec.lines[0].text = "Agadir beach".into();
        spec.lines[1].text = "Summer".into();
        assert!(!refill(
            &mut spec,
            &fill(Some("Taghazout"), Some("13 June 2026"))
        ));
        assert_eq!(text(&spec), ["Agadir beach", "Summer"]);
        // An emptied line is filled again.
        spec.lines[1].text.clear();
        assert!(refill(&mut spec, &fill(None, Some("13 June 2026"))));
        assert_eq!(text(&spec), ["Agadir beach", "13 June 2026"]);

        // A title whose second line was removed gets it back only for a date.
        let mut one = TitleSpec::new(Template::PlaceAndDate, ["Fes"]);
        assert!(!refill(&mut one, &fill(None, None)));
        assert_eq!(one.lines.len(), 1);
        assert!(refill(&mut one, &fill(None, Some("14 June 2026"))));
        assert_eq!(text(&one), ["Fes", "14 June 2026"]);
    }

    #[test]
    fn solid_colors_round_trip() {
        let c = fc_titles::Color::rgb(26, 128, 255);
        assert_eq!(solid_color(&solid_generator(c)), Some(c));
        assert_eq!(hex(c), "#1A80FF");
    }
}
