//! Placing clips from the media browser on the timeline: append, insert and overwrite, and what
//! dropping them there does (`ui/timeline/media_drag.rs`).
//!
//! Which tracks a clip goes to follows from what it has: a picture goes to the first video
//! track that isn't locked and its sound, linked, to the audio track of the same number, or to
//! another where it would cut into other sound (`sound_room.rs`); music and voice go to audio
//! tracks only, and a clip without sound leaves the audio tracks alone. Nothing is dropped
//! silently: the sound of a picture gets a new track where there is no other, and music that has
//! nowhere to go is refused with the reason. A drop names the track: a video track takes the
//! picture, with its sound where the commands put it, and an audio track the sound alone.
//!
//! The first clip with a picture also sets the timeline's frame rate, in the same undo step,
//! unless the user chose one before ([`Workspace::choose_rate`]), which the project remembers.
//! Music or a title placed before it takes the rate from the first clip in the browser, if there
//! is one, and moves to the frames of the first shot's rate when that comes. So do the playhead
//! and the marks, and the timeline keeps the same time in view.

use std::borrow::Cow;

use fc_core::{ClipId, FrameRate, MediaId, Rounding, Time, TrackId};
use fc_timeline::{Edit, NewClip, Project, Sequence, Track, TrackKind};
use gpui::{ClickEvent, Context, Window};

use crate::commands;
use crate::media::{Marks, MediaItem, SourceState, whole_frames};
use crate::selection::TimelineSelection;
use crate::sound_room::sound_track;
use crate::ui::menu::{MenuItem, MenuRow};
use crate::workspace::{ViewerMode, Workspace, clip_rate, one_step};

/// Where clips from the browser go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// After the last clip.
    Append,
    /// At this time, pushing later material right.
    Insert(Time),
    /// At this time, over what is there.
    Overwrite(Time),
}

impl Place {
    /// What it does, for "Cannot ... Coast".
    fn verb(self) -> &'static str {
        match self {
            Place::Append => "append",
            Place::Insert(_) => "insert",
            Place::Overwrite(_) => "place",
        }
    }
}

/// The track clips from the browser are meant for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Onto {
    /// The first that aren't locked (see [`target_tracks`]).
    Free,
    Track(TrackId),
    /// A new video track over the others, or a new audio track under them.
    NewTrack(TrackKind),
}

/// The tracks clips are placed on, once they are there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lane {
    /// A video track for the pictures, or an audio track for the sound alone.
    pub track: TrackId,
    /// Where the sound of the pictures on a video track goes.
    pub sound: Option<TrackId>,
    /// Where clips that are only sound go, meant for a video track.
    pub music: Option<TrackId>,
}

/// Clips from the browser on their way to the timeline: the edit, and what is said about it.
#[derive(Debug)]
pub(crate) struct Placing {
    pub edit: Edit,
    /// The track the sound goes on, in words, when it isn't the one of the picture's number.
    pub sound: Option<String>,
    place: Place,
    /// The rate the timeline gets with the first of them, and the clip that is from.
    new_rate: Option<(FrameRate, String)>,
    /// Why the timeline keeps its rate, when the first shot would have given it another.
    stays: Option<&'static str>,
}

/// Why clips from the browser can't be placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    /// The clip it is about.
    pub clip: String,
    pub why: String,
    pub place: Place,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Cannot {} {}: {}",
            self.place.verb(),
            self.clip,
            self.why
        )
    }
}

/// Which streams of a clip are placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Streams {
    pub video: bool,
    pub audio: bool,
}

impl Streams {
    pub const PICTURE: Streams = Streams {
        video: true,
        audio: false,
    };
    pub const SOUND: Streams = Streams {
        video: false,
        audio: true,
    };
}

/// The frame rates a sequence can have, in the order of the commands that choose them.
pub fn rates() -> [FrameRate; 8] {
    [
        FrameRate::new(24_000, 1001),
        FrameRate::FPS_24,
        FrameRate::FPS_25,
        FrameRate::new(30_000, 1001),
        FrameRate::FPS_30,
        FrameRate::new(50, 1),
        FrameRate::new(60_000, 1001),
        FrameRate::FPS_60,
    ]
}

/// The sequence rate for a clip at `rate`: the nearest one a sequence can have. A phone's
/// variable rate (29.98) becomes 29.97 or 30, high-speed footage plays at 60.
pub fn sequence_rate_for(rate: FrameRate) -> FrameRate {
    let distance = |r: &FrameRate| {
        let (a, b) = (r.as_rational(), rate.as_rational());
        if a > b { a - b } else { b - a }
    };
    rates()
        .into_iter()
        .min_by_key(distance)
        .unwrap_or(FrameRate::FPS_24)
}

pub fn is_empty(seq: &Sequence) -> bool {
    seq.tracks().all(|t| t.clips().is_empty())
}

/// Whether the first shot leaves the rate as it is because the user chose it. In older projects,
/// which don't say, one that isn't the default was chosen.
fn rate_chosen(seq: &Sequence) -> bool {
    let not_default = seq.frame_rate() != FrameRate::FPS_24;
    seq.frame_rate_chosen().unwrap_or(not_default)
}

/// Why the rate of `seq` can't change, to put after "because"; `None` when it can.
fn rate_fixed_by(seq: &Sequence) -> Option<&'static str> {
    if seq.frame_rate_is_free() {
        return None;
    }
    let locked = |t: &Track| t.flags().locked && !t.clips().is_empty();
    Some(if has_shots(seq) {
        "there are shots on the timeline"
    } else if seq.tracks().any(locked) {
        "a track with clips is locked"
    } else {
        "there are transitions on the timeline"
    })
}

fn has_shots(seq: &Sequence) -> bool {
    let video = seq.tracks_of(TrackKind::Video);
    video.flat_map(Track::clips).any(|c| !c.is_generator())
}

/// Where a clip meant for `at` goes on a timeline that gets `new_rate` with it. What is there
/// moves to the nearest frames ([`Edit::SetFrameRate`]), and so does the place, so that a clip
/// put where a title ends still starts there.
pub(crate) fn placed_at(at: Time, rate: FrameRate, new_rate: Option<FrameRate>) -> Time {
    match new_rate {
        Some(new) => crate::timescale::snap_to_frame(at, new, Rounding::Nearest),
        None => crate::timescale::snap_to_frame(at, rate, Rounding::Down),
    }
}

/// Where clips go with the playhead on `shown`. No frame starts at the end of the timeline, so
/// a playhead sent there (`at_end`) shows the last one; clips placed one after another, or
/// after going to the end, still don't replace it. Not if the end has moved since.
fn placing_time(seq: &Sequence, shown: Time, at_end: Option<Time>) -> Time {
    let rate = seq.frame_rate();
    let end = rate.frame_at(seq.duration(), Rounding::Up);
    let there = at_end.is_some_and(|t| rate.frame_at(t, Rounding::Up) == end);
    if there && rate.frame_at(shown, Rounding::Down) >= end - 1 {
        rate.time_of_frame(end)
    } else {
        shown
    }
}

/// The end of `seq` when it isn't after the playhead on `shown`: the timeline got shorter there
/// (a cut, an undo). The playhead then shows the last frame, as if sent to the end.
fn end_reached(seq: &Sequence, shown: Time) -> Option<Time> {
    let end = seq.frame_rate().time_of_frame(seq.frames());
    (shown >= end).then_some(end)
}

/// The clip whose rate a timeline without shots takes when `placed` go on it: the first with a
/// picture, else the first of all in the browser.
fn sets_rate<'a>(placed: &'a [MediaItem], browser: &'a [MediaItem]) -> Option<&'a MediaItem> {
    let shows = |m: &&MediaItem| m.has_video && m.state == SourceState::Ready;
    placed.iter().chain(browser).find(shows)
}

/// Whether `track` holds only sound of its own (music, voice), not the sound of pictures.
fn is_free_sound(track: &Track, seq: &Sequence) -> bool {
    track.clips().iter().all(|c| {
        !seq.tracks_of(TrackKind::Video)
            .flat_map(|t| t.clips())
            .any(|v| c.link.is_some() && v.link == c.link)
    })
}

/// The tracks of `kind` that aren't locked, each with its number from 0.
pub(crate) fn open_tracks(seq: &Sequence, kind: TrackKind) -> Vec<(usize, &Track)> {
    let tracks = seq.tracks_of(kind).enumerate();
    tracks.filter(|(_, t)| !t.flags().locked).collect()
}

fn no_audio(seq: &Sequence) -> &'static str {
    match seq.tracks_of(TrackKind::Audio).next() {
        Some(_) => "every audio track is locked",
        None => "there is no audio track",
    }
}

/// The first of `tracks` that isn't muted, as nobody would hear sound there; else the first.
fn first_heard<'a>(mut tracks: impl Iterator<Item = &'a Track> + Clone) -> Option<&'a Track> {
    let heard = tracks.clone().find(|t| !t.flags().muted);
    heard.or_else(|| tracks.next())
}

/// The audio track for the sound of a picture on video track `number`: the one of the same
/// number, else the first that isn't locked, a muted one only if there is no other.
fn sound_beside(seq: &Sequence, number: usize) -> Result<TrackId, &'static str> {
    let audio = open_tracks(seq, TrackKind::Audio);
    let same = audio.iter().find(|(i, _)| *i == number).map(|(_, t)| *t);
    let sound = same.or_else(|| first_heard(audio.iter().map(|(_, t)| *t)));
    sound.map(Track::id).ok_or_else(|| no_audio(seq))
}

/// The tracks a clip with `streams` goes to, or why there are none.
pub fn target_tracks(seq: &Sequence, streams: Streams) -> Result<Vec<TrackId>, &'static str> {
    if !streams.video {
        if !streams.audio {
            return Err("it has no picture or sound");
        }
        // Music gets a track of its own while there is one, so it doesn't land after the
        // last shot's sound.
        let audio = open_tracks(seq, TrackKind::Audio);
        let own = audio
            .iter()
            .filter(|(i, t)| *i > 0 && is_free_sound(t, seq));
        let track = first_heard(own.map(|(_, t)| *t)).or_else(|| audio.first().map(|(_, t)| *t));
        return Ok(vec![track.ok_or_else(|| no_audio(seq))?.id()]);
    }
    let video = open_tracks(seq, TrackKind::Video);
    let &(number, picture) =
        video
            .first()
            .ok_or_else(|| match seq.tracks_of(TrackKind::Video).next() {
                Some(_) => "every video track is locked",
                None => "there is no video track",
            })?;
    let mut tracks = vec![picture.id()];
    if streams.audio {
        tracks.push(sound_beside(seq, number)?);
    }
    Ok(tracks)
}

/// The tracks of `lane` a clip with `streams` goes to: on a video track its picture there and
/// its sound beside it, on an audio track the sound alone. Whether the track is locked is for
/// the edit to say.
fn tracks_on(seq: &Sequence, streams: Streams, lane: Lane) -> Result<Vec<TrackId>, &'static str> {
    if seq.track(lane.track).map(Track::kind) == Some(TrackKind::Audio) {
        return if streams.audio {
            Ok(vec![lane.track])
        } else {
            Err("it has no sound")
        };
    }
    if !streams.video && !streams.audio {
        return Err("it has no picture or sound");
    }
    let mut tracks = Vec::new();
    tracks.extend(streams.video.then_some(lane.track));
    if streams.audio {
        let sound = if streams.video {
            lane.sound
        } else {
            lane.music
        };
        tracks.push(sound.ok_or_else(|| no_audio(seq))?);
    }
    Ok(tracks)
}

/// The part of a clip that is placed: its marks, or all of it, in whole frames of `rate` so
/// later edits stay on the grid.
pub fn placed_part(
    item: &MediaItem,
    marks: Marks,
    rate: FrameRate,
) -> Result<NewClip, &'static str> {
    match &item.state {
        SourceState::Ready => {}
        SourceState::Checking => return Err("it is still being read"),
        SourceState::Missing => return Err("it is missing; relink it first"),
        SourceState::Unreadable(_) => return Err("it can't be read"),
        SourceState::Changed(_) => return Err("its file was replaced; relink it first"),
    }
    let Some((start, end)) = marks.range(item.duration) else {
        return Err(if item.duration.is_none() {
            "its length is not known yet; mark in and out first"
        } else {
            "the marked range is empty"
        });
    };
    let frames = whole_frames((start, end), item.duration, rate);
    Ok(NewClip::new(item.id, start, rate.time_of_frame(frames)))
}

/// The edits that place `parts` one after another, on the tracks the commands choose or on
/// `lane`. A later clip starts where the one before ended. Refused, also says which part it is.
pub fn placement(
    seq: &Sequence,
    parts: &[(Streams, NewClip)],
    lane: Option<Lane>,
    place: Place,
) -> Result<Vec<Edit>, (usize, &'static str)> {
    let mut offset = Time::ZERO;
    let mut edits = Vec::with_capacity(parts.len());
    for (i, (streams, clip)) in parts.iter().enumerate() {
        let tracks = match lane {
            Some(lane) => tracks_on(seq, *streams, lane),
            None => target_tracks(seq, *streams),
        };
        let tracks = tracks.map_err(|why| (i, why))?;
        let duration = clip.duration;
        let clip = clip.clone();
        edits.push(match place {
            Place::Append => Edit::Append { tracks, clip },
            Place::Insert(at) => Edit::Insert {
                tracks,
                at: at + offset,
                clip,
            },
            Place::Overwrite(at) => Edit::Overwrite {
                tracks,
                at: at + offset,
                clip,
            },
        });
        offset += duration;
    }
    Ok(edits)
}

/// What [`placement_onto`] plans.
#[derive(Debug)]
pub(crate) struct Planned {
    pub edits: Vec<Edit>,
    /// See [`Placing::sound`].
    pub sound: Option<String>,
}

/// [`placement`] on sequence `seq` of `project` for each [`Onto`], after the edits `first` and
/// those that make the tracks it needs. The sound of pictures cuts into no other sound; without
/// room for it, it gets a new track.
pub(crate) fn placement_onto(
    project: &Project,
    seq: usize,
    first: Vec<Edit>,
    parts: &[(Streams, NewClip)],
    onto: Onto,
    place: Place,
) -> Result<Planned, (usize, String)> {
    let because = |why: String| (0, why);
    let words = |(i, why): (usize, &str)| (i, why.to_string());
    let mut edits = first;
    let there = after(project, seq, &edits).map_err(because)?;
    let mut heard = Cow::Borrowed(parts);
    let mut music = None;
    let (track, kind) = match onto {
        Onto::Free => {
            // What is only sound goes over the music track, as asked: only pictures bring sound
            // to a track nobody sees chosen.
            for (streams, _) in heard.to_mut() {
                streams.audio &= streams.video;
            }
            if !heard.iter().any(|(s, _)| s.audio) {
                edits.extend(placement(&there, parts, None, place).map_err(words)?);
                return Ok(Planned { edits, sound: None });
            }
            let first_of = |s| target_tracks(&there, s).map(|tracks| tracks.first().copied());
            music = first_of(Streams::SOUND).ok().flatten();
            let shown = parts.iter().position(|(s, _)| s.video).unwrap_or(0);
            let track = first_of(Streams::PICTURE).map_err(|why| words((shown, why)))?;
            (track, TrackKind::Video)
        }
        // One that isn't there is refused by the edit.
        Onto::Track(id) => {
            let kind = there.track(id).map(Track::kind);
            (Some(id), kind.unwrap_or(TrackKind::Video))
        }
        Onto::NewTrack(kind) => (None, kind),
    };
    let add = |kind| Edit::AddTrack { kind, index: None };
    let mut adds = Vec::new();
    if track.is_none() {
        adds.push(add(kind));
    }
    let beside = kind == TrackKind::Video && heard.iter().any(|(s, _)| s.audio);
    let mut sound = None;
    if beside {
        sound = sound_track(&there, track, &heard, place);
        if sound.is_none() {
            adds.push(add(TrackKind::Audio));
        }
    }
    let with = if adds.is_empty() {
        Cow::Borrowed(&*there)
    } else {
        edits.extend(adds);
        // The tracks get the same IDs again when the whole step is made.
        after(project, seq, &edits).map_err(because)?
    };
    let new = |kind| {
        let mut tracks = with.tracks_of(kind).map(Track::id);
        tracks.find(|id| there.track(*id).is_none())
    };
    let track = track.or_else(|| new(kind));
    let track = track.ok_or_else(|| because("there is no track to put it on".to_string()))?;
    let sound = sound.or_else(|| new(TrackKind::Audio).filter(|_| beside));
    let lane = Lane {
        track,
        sound,
        music: music.or(sound),
    };
    edits.extend(placement(&with, parts, Some(lane), place).map_err(words)?);
    let sound = sound.filter(|id| number(&with, *id) != number(&with, track));
    let sound = sound.map(|id| {
        let title = crate::names::track_title(&with, id);
        match there.track(id) {
            Some(_) => title,
            None => format!("a new track, {title}"),
        }
    });
    Ok(Planned { edits, sound })
}

/// Sequence `seq` of `project` as `edits` would leave it.
fn after<'a>(
    project: &'a Project,
    seq: usize,
    edits: &[Edit],
) -> Result<Cow<'a, Sequence>, String> {
    if edits.is_empty() {
        let there = project.sequence(seq).map(Cow::Borrowed);
        return there.ok_or_else(|| "there is no timeline".to_string());
    }
    let edits = edits.to_vec();
    match project.preview(seq, &Edit::Batch { edits }) {
        Ok((seq, _)) => Ok(Cow::Owned(seq)),
        Err(e) => Err(e.to_string()),
    }
}

/// The place of `track` among those of its kind, from 0.
fn number(seq: &Sequence, track: TrackId) -> Option<usize> {
    let kind = seq.track(track)?.kind();
    seq.tracks_of(kind).position(|t| t.id() == track)
}

impl Workspace {
    /// Appends the selected clips (their marked ranges) to the end of the timeline, as one undo
    /// step, and moves the playhead to the end of them.
    pub fn append_to_timeline(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.place_media(Place::Append, cx);
    }

    /// Inserts the selected clips at the playhead, pushing later clips right.
    pub fn insert_at_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.place_media(Place::Insert(self.placing_time()), cx);
    }

    /// Puts the selected clips at the playhead over what is there.
    pub fn overwrite_at_playhead(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.place_media(Place::Overwrite(self.placing_time()), cx);
    }

    /// The timeline frame clips are placed at: the one on screen, also while playing, or the
    /// end if the playhead was sent there.
    pub(crate) fn placing_time(&self) -> Time {
        let shown = self.live_time(ViewerMode::Timeline);
        let paused = self.timeline_rate.is_zero();
        let at_end = self.tl.at_end.filter(|_| paused);
        placing_time(self.sequence(), shown, at_end)
    }

    /// Whether the timeline takes the rate of the first shot placed on it.
    pub(crate) fn takes_first_rate(&self) -> bool {
        self.sequence().frame_rate_is_free() && !rate_chosen(self.sequence())
    }

    /// The rate the timeline takes when `items` are the first on it (none: a title or a color
    /// is), or the first after titles and music, and the clip it is from; `None` when it keeps
    /// its own.
    pub(crate) fn rate_from_first(&self, items: &[MediaItem]) -> Option<(FrameRate, String)> {
        let free = self.sequence().frame_rate_is_free();
        free.then(|| self.rate_of_first(items)).flatten()
    }

    /// The rate `items` would give the timeline if it were free to change.
    fn rate_of_first(&self, items: &[MediaItem]) -> Option<(FrameRate, String)> {
        if rate_chosen(self.sequence()) {
            return None;
        }
        let first = sets_rate(items, &self.media)?;
        let video = self.library.catalog.get(first.id)?.video()?;
        let rate = sequence_rate_for(clip_rate(video)?);
        (rate != self.rate()).then(|| (rate, first.name.clone()))
    }

    fn place_media(&mut self, place: Place, cx: &mut Context<Self>) {
        let items = self.media_items(&self.chosen_media());
        if items.is_empty() {
            self.show_message("Select a clip in the media browser first", true, cx);
            return;
        }
        match self.plan_media(&items, place, Onto::Free) {
            Ok(placing) => {
                if let Some(clips) = self.place_planned(&items, placing, cx) {
                    self.show_placed(clips, cx);
                }
            }
            Err(refused) => self.show_message(refused.to_string(), true, cx),
        }
    }

    pub(crate) fn media_items(&self, ids: &[MediaId]) -> Vec<MediaItem> {
        let items = ids.iter().filter_map(|id| self.media_item(*id));
        items.cloned().collect()
    }

    /// The parts of `items` that are placed on a timeline of `rate`: their marked ranges.
    fn media_parts(
        &self,
        items: &[MediaItem],
        rate: FrameRate,
    ) -> Result<Vec<(Streams, NewClip)>, (usize, &'static str)> {
        let part = |(i, item): (usize, &MediaItem)| {
            let marks = self.marks.get(&item.id).copied().unwrap_or_default();
            let streams = Streams {
                video: item.has_video,
                audio: item.has_audio,
            };
            let part = placed_part(item, marks, rate);
            part.map(|clip| (streams, clip)).map_err(|why| (i, why))
        };
        items.iter().enumerate().map(part).collect()
    }

    /// How long `items` are on the timeline, one after another; zero when one can't be placed.
    pub(crate) fn placed_length(&self, items: &[MediaItem]) -> Time {
        let rate = self.rate_from_first(items);
        let rate = rate.map_or_else(|| self.rate(), |(rate, _)| rate);
        let parts = self.media_parts(items, rate).unwrap_or_default();
        parts
            .iter()
            .fold(Time::ZERO, |sum, (_, clip)| sum + clip.duration)
    }

    /// What placing `items` would do, as one undo step, without doing it.
    pub(crate) fn plan_media(
        &self,
        items: &[MediaItem],
        place: Place,
        onto: Onto,
    ) -> Result<Placing, Refused> {
        let refused = |i: usize, why: String| Refused {
            clip: items.get(i).map_or_else(String::new, |m| m.name.clone()),
            why,
            place,
        };
        let seq = self.sequence();
        let new_rate = self.rate_from_first(items);
        let pictures = match onto {
            Onto::Track(id) => seq.track(id).map(Track::kind) != Some(TrackKind::Audio),
            Onto::NewTrack(kind) => kind == TrackKind::Video,
            Onto::Free => true,
        };
        // The first shot fixes the rate also when it couldn't set it: said, or its motion would
        // only look wrong.
        let stays = rate_fixed_by(seq).filter(|_| {
            !has_shots(seq)
                && pictures
                && items.iter().any(|m| m.has_video)
                && self.rate_of_first(items).is_some()
        });
        let rate = new_rate.as_ref().map_or_else(|| self.rate(), |(r, _)| *r);
        let on_grid = |t| placed_at(t, rate, new_rate.as_ref().map(|(r, _)| *r));
        let place = match place {
            Place::Append => Place::Append,
            Place::Insert(at) => Place::Insert(on_grid(at)),
            Place::Overwrite(at) => Place::Overwrite(on_grid(at)),
        };
        let parts = self.media_parts(items, rate);
        let parts = parts.map_err(|(i, why)| refused(i, why.to_string()))?;
        let first = new_rate
            .iter()
            .map(|(rate, _)| Edit::SetFrameRate { rate: *rate })
            .collect();
        let planned = placement_onto(&self.project, self.seq, first, &parts, onto, place);
        let Planned { edits, sound } = planned.map_err(|(i, why)| refused(i, why))?;
        let edit = one_step(edits).ok_or_else(|| refused(0, "there is nothing to place".into()))?;
        Ok(Placing {
            edit,
            sound,
            place,
            new_rate,
            stays,
        })
    }

    /// Makes what [`Workspace::plan_media`] planned for `items` and says so. Returns the new
    /// clips, or `None` when the project refused them.
    pub(crate) fn place_planned(
        &mut self,
        items: &[MediaItem],
        placing: Placing,
        cx: &mut Context<Self>,
    ) -> Option<Vec<ClipId>> {
        for item in items {
            self.verify_when_opened(item.id);
        }
        let created = self.apply_edit(placing.edit, cx)?;
        let what = match items {
            [one] => one.name.clone(),
            many => format!("{} clips", many.len()),
        };
        let done = match placing.place {
            Place::Append => "Appended",
            Place::Insert(_) => "Inserted",
            Place::Overwrite(_) => "Placed",
        };
        let mut text = format!("{done} {what}");
        if let Some(track) = placing.sound.filter(|_| items.iter().any(|m| m.has_video)) {
            let whose = if items.len() == 1 { "its" } else { "their" };
            text.push_str(&format!(" \u{b7} {whose} sound is on {track}"));
        }
        if let Some((rate, from)) = placing.new_rate {
            let like = match items {
                [one] if one.has_video => "the clip".to_string(),
                _ => from,
            };
            text.push_str(&format!(
                " \u{b7} the timeline is {} now, like {like}",
                crate::timecode::rate_label(rate)
            ));
        } else if let Some(why) = placing.stays {
            let rate = crate::timecode::rate_label(self.rate());
            text.push_str(&format!(" \u{b7} the timeline stays {rate} because {why}"));
        }
        self.show_message(text, false, cx);
        Some(created.clips)
    }

    /// Selects clips that were just placed, with the playhead at their end and in view.
    pub(crate) fn show_placed(&mut self, clips: Vec<ClipId>, cx: &mut Context<Self>) {
        let placed = self.sequence().clips_of(&clips);
        let end = placed.iter().map(|(_, c)| c.timeline_end()).max();
        self.selection = TimelineSelection::clips_from(clips);
        if let Some(end) = end {
            self.seek_timeline(end, cx);
            self.tl.at_end = Some(end);
            let width = f64::from(f32::from(self.tl.lanes.get().size.width));
            if width > 0.0 {
                self.tl.scale.reveal(end, width);
            }
        }
    }

    // ----- The sequence's frame rate --------------------------------------------------------

    /// Why the frame rate can't be changed; `None` when it can.
    pub fn rate_fixed_because(&self) -> Option<String> {
        let why = rate_fixed_by(self.sequence())?;
        Some(format!("The frame rate can't change because {why}"))
    }

    /// After every change to the project: when the timeline has another frame rate now, what the
    /// user left on its frames moves to the nearest of the new ones, as the clips did.
    pub(crate) fn follow_rate(&mut self) {
        let rate = self.rate();
        if self.tl.scale.rate == rate {
            return;
        }
        self.tl.scale.set_rate(rate);
        self.move_timeline_marks(rate);
        // Playing, the engine says where it is.
        if self.timeline_rate.is_zero() {
            self.playhead = crate::timescale::snap_to_frame(self.playhead, rate, Rounding::Nearest);
            self.tl.pending_seek = Some(self.playhead);
        }
    }

    /// After every change to the project: where the playhead stands past the end now, clips go
    /// after the last frame, not over it.
    pub(crate) fn follow_end(&mut self) {
        // Playing, the engine says where it is.
        if self.timeline_rate.is_zero()
            && let Some(end) = end_reached(self.sequence(), self.playhead)
        {
            self.tl.at_end = Some(end);
        }
    }

    /// Gives a timeline without shots this frame rate; the first one then doesn't change it.
    pub fn choose_rate(&mut self, rate: FrameRate, cx: &mut Context<Self>) {
        if let Some(why) = self.rate_fixed_because() {
            self.show_message(why, true, cx);
            return;
        }
        if self
            .apply_edit(Edit::ChooseFrameRate { rate }, cx)
            .is_none()
        {
            return;
        }
        self.show_message(
            format!("The timeline is {}", crate::timecode::rate_label(rate)),
            false,
            cx,
        );
    }

    /// The command for the rate at `INDEX` of [`rates`].
    pub fn choose_rate_at<const INDEX: usize>(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.choose_rate(rates()[INDEX], cx);
    }

    /// The menu of frame rates, from the status bar.
    pub fn open_rate_menu(&mut self, e: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mac = self.is_mac(cx);
        let rows = commands::rate_commands()
            .into_iter()
            .zip(rates())
            .map(|(command, rate)| {
                let item = MenuItem::command(crate::timecode::rate_label(rate), command, mac)
                    .checked(rate == self.rate());
                MenuRow::Item(match self.rate_fixed_because() {
                    Some(why) => item.disabled(why),
                    None => item,
                })
            })
            .collect();
        self.open_menu(rows, e.position(), window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_timeline::TrackFlags;

    const BOTH: Streams = Streams {
        video: true,
        audio: true,
    };
    const PICTURE: Streams = Streams::PICTURE;
    const SOUND: Streams = Streams::SOUND;

    fn labels(seq: &Sequence, streams: Streams) -> Result<Vec<String>, &'static str> {
        let tracks = target_tracks(seq, streams)?;
        Ok(tracks
            .into_iter()
            .map(|t| crate::names::track_label(seq, t))
            .collect())
    }

    fn lock(p: &mut Project, kind: TrackKind, index: usize) {
        let track = p.sequence(0).unwrap().tracks_of(kind).nth(index).unwrap();
        let track = track.id();
        let flags = TrackFlags {
            locked: true,
            ..TrackFlags::default()
        };
        p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
    }

    fn media(p: &mut Project, name: &str) -> NewClip {
        let id = p.add_media(name);
        NewClip::new(id, Time::ZERO, Time::from_secs_int(2))
    }

    /// Music first: the rate is fixed from then on, so it comes from the clips it is for.
    #[test]
    fn an_empty_timeline_takes_a_picture_s_rate() {
        let item = |id, has_video, state| MediaItem {
            has_video,
            state,
            ..MediaItem::new(MediaId(id), "a.mov")
        };
        let music = item(1, false, SourceState::Ready);
        let gone = item(2, true, SourceState::Missing);
        let (a, b) = (
            item(3, true, SourceState::Ready),
            item(4, true, SourceState::Ready),
        );
        let browser = [music.clone(), gone.clone(), a, b.clone()];
        let from = |placed: &[MediaItem]| sets_rate(placed, &browser).map(|m| m.id.0);
        assert_eq!(from(&[music.clone(), b]), Some(4));
        assert_eq!(from(std::slice::from_ref(&music)), Some(3));
        let alone = [music.clone(), gone];
        assert!(sets_rate(&[music], &alone).is_none());
    }

    #[test]
    fn clips_placed_at_the_end_go_after_the_last_frame() {
        let rate = FrameRate::FPS_24;
        let p = crate::demo::demo().project;
        let end = p.sequence(0).unwrap().duration();
        let last = end - rate.frame_duration();
        let at = |p: &Project, shown, at_end| placing_time(p.sequence(0).unwrap(), shown, at_end);
        assert_eq!(at(&p, last, Some(end)), end);
        // The engine hasn't answered yet, or the user moved there: what is shown counts.
        assert_eq!(at(&p, end, Some(end)), end);
        assert_eq!(at(&p, last, None), last);
        let before = last - rate.frame_duration();
        assert_eq!(at(&p, before, Some(end)), before);
        // The end was somewhere else.
        assert_eq!(at(&p, last, Some(last)), last);
        let empty = crate::demo::empty();
        assert_eq!(at(&empty, Time::ZERO, Some(Time::ZERO)), Time::ZERO);
    }

    #[test]
    fn a_timeline_that_gets_shorter_leaves_the_playhead_at_its_end() {
        let rate = FrameRate::FPS_24;
        let mut p = crate::demo::demo().project;
        let frame = rate.frame_duration();
        let short = p.sequence(0).unwrap().duration();
        let v1 = p.sequence(0).unwrap().tracks().next().unwrap().id();
        let shot = NewClip::new(p.media()[0].id(), Time::ZERO, rate.time_of_frame(48));
        let made = p.apply(
            0,
            Edit::Overwrite {
                tracks: vec![v1],
                at: short,
                clip: shot,
            },
        );
        made.unwrap();
        let shown = p.sequence(0).unwrap().duration() - frame;
        assert_eq!(end_reached(p.sequence(0).unwrap(), shown), None);

        // The clip under the playhead is undone. What the engine shows then is the last frame.
        assert!(p.undo());
        let seq = p.sequence(0).unwrap();
        let at_end = end_reached(seq, shown);
        assert_eq!(at_end, Some(short));
        for shown in [shown, short - frame] {
            assert_eq!(placing_time(seq, shown, at_end), short);
        }
        // A playhead on what is left stays where it is.
        assert_eq!(end_reached(seq, short - frame), None);
        assert_eq!(end_reached(seq, short), Some(short));
    }

    fn reopened(p: &Project) -> Project {
        Project::from_json(&p.to_json().unwrap()).unwrap()
    }

    #[test]
    fn a_chosen_rate_is_kept_when_the_project_is_opened_again() {
        let chosen = |p: &Project| rate_chosen(reopened(p).sequence(0).unwrap());
        for rate in [FrameRate::FPS_24, FrameRate::FPS_25] {
            let mut p = crate::demo::empty();
            assert!(!chosen(&p));
            // From footage, for a title: the first shot may still be another.
            p.apply(0, Edit::SetFrameRate { rate }).unwrap();
            assert!(!chosen(&p));
            p.apply(0, Edit::ChooseFrameRate { rate }).unwrap();
            assert!(chosen(&p), "{rate:?}");
            assert!(p.undo());
            assert!(!chosen(&p));
            // Saved before projects said it.
            let mut old: serde_json::Value = serde_json::from_str(&p.to_json().unwrap()).unwrap();
            let seq = old["sequences"][0].as_object_mut().unwrap();
            seq.remove("frame_rate_chosen");
            let old = Project::from_json(&old.to_string()).unwrap();
            assert_eq!(chosen(&old), rate == FrameRate::FPS_25);
        }
    }

    #[test]
    fn what_keeps_the_rate_is_named() {
        let mut p = crate::demo::empty();
        let why = |p: &Project| rate_fixed_by(p.sequence(0).unwrap());
        let v1 = p.sequence(0).unwrap().tracks().next().unwrap().id();
        let color = Edit::PlaceGenerator {
            tracks: vec![v1],
            placement: fc_timeline::Placement::Append,
            generator: fc_timeline::Generator::solid_color([0.0; 3]),
            duration: Time::from_secs_int(4),
        };
        let first = p.apply(0, color.clone()).unwrap().clips[0];
        p.apply(0, color).unwrap();
        assert_eq!(why(&p), None);
        lock(&mut p, TrackKind::Video, 0);
        assert_eq!(why(&p), Some("a track with clips is locked"));
        assert!(p.undo());
        let dissolve = Edit::AddTransition {
            clip: first,
            transition: fc_timeline::TransitionSpec::new(
                fc_timeline::TransitionKind::CrossDissolve,
                Time::from_secs_int(1),
            ),
            with_linked: false,
        };
        p.apply(0, dissolve).unwrap();
        assert_eq!(why(&p), Some("there are transitions on the timeline"));
        let clip = media(&mut p, "shot.mov");
        let tracks = vec![v1];
        p.apply(0, Edit::Append { tracks, clip }).unwrap();
        assert_eq!(why(&p), Some("there are shots on the timeline"));
    }

    /// A title made before anything was imported, then the first shot right after it.
    #[test]
    fn the_first_shot_after_a_title_still_sets_the_rate() {
        let (old, new) = (FrameRate::FPS_24, FrameRate::new(30_000, 1001));
        for place in [
            Place::Append,
            Place::Insert(old.time_of_frame(97)),
            Place::Overwrite(old.time_of_frame(97)),
        ] {
            let mut p = crate::demo::empty();
            let v1 = p.sequence(0).unwrap().tracks().next().unwrap().id();
            p.apply(
                0,
                Edit::PlaceGenerator {
                    tracks: vec![v1],
                    placement: fc_timeline::Placement::Append,
                    generator: fc_timeline::Generator::solid_color([0.0; 3]),
                    duration: old.time_of_frame(97),
                },
            )
            .unwrap();
            let shot = media(&mut p, "shot.mov");
            let seq = p.sequence(0).unwrap();
            assert!(seq.frame_rate_is_free());
            let on_grid = |at| placed_at(at, old, Some(new));
            let place = match place {
                Place::Append => Place::Append,
                Place::Insert(at) => Place::Insert(on_grid(at)),
                Place::Overwrite(at) => Place::Overwrite(on_grid(at)),
            };
            let mut edits = placement(seq, &[(PICTURE, shot)], None, place).unwrap();
            edits.insert(0, Edit::SetFrameRate { rate: new });
            p.apply(0, one_step(edits).unwrap()).unwrap();
            let seq = p.sequence(0).unwrap();
            assert_eq!(seq.frame_rate(), new);
            let [title, shot] = seq.track(v1).unwrap().clips() else {
                panic!("the title was cut: {seq:?}");
            };
            assert_eq!(title.timeline_end(), shot.timeline_start);
            assert_eq!(title.duration, new.time_of_frame(121));
            assert!(!seq.frame_rate_is_free());
        }
    }

    #[test]
    fn streams_decide_the_tracks() {
        let mut p = crate::demo::empty();
        let on = |p: &Project, s| labels(p.sequence(0).unwrap(), s);
        assert_eq!(on(&p, BOTH).unwrap(), ["V1", "A1"]);
        assert_eq!(on(&p, PICTURE).unwrap(), ["V1"]);
        assert_eq!(
            on(&p, SOUND).unwrap(),
            ["A2"],
            "music beside the shots' sound"
        );
        // A locked V1: picture and sound go one track up together.
        lock(&mut p, TrackKind::Video, 0);
        assert_eq!(on(&p, BOTH).unwrap(), ["V2", "A2"]);
        // Its partner locked too: any audio track, never no sound.
        lock(&mut p, TrackKind::Audio, 1);
        assert_eq!(on(&p, BOTH).unwrap(), ["V2", "A1"]);
        assert_eq!(on(&p, SOUND).unwrap(), ["A1"]);
        lock(&mut p, TrackKind::Audio, 0);
        assert_eq!(on(&p, BOTH), Err("every audio track is locked"));
        assert_eq!(on(&p, PICTURE).unwrap(), ["V2"]);
        lock(&mut p, TrackKind::Video, 1);
        assert_eq!(on(&p, PICTURE), Err("every video track is locked"));
    }

    /// Two songs in a row share the music track, also when shots with sound came before.
    #[test]
    fn music_stays_off_the_shots_sound() {
        let mut p = crate::demo::empty();
        let shot = media(&mut p, "shot.mov");
        let song = media(&mut p, "song.wav");
        for part in [(BOTH, shot), (SOUND, song.clone()), (SOUND, song)] {
            let seq = p.sequence(0).unwrap();
            let edits = placement(seq, &[part], None, Place::Append).unwrap();
            p.apply(0, one_step(edits).unwrap()).unwrap();
        }
        let seq = p.sequence(0).unwrap();
        let counts: Vec<usize> = seq
            .tracks_of(TrackKind::Audio)
            .map(|t| t.clips().len())
            .collect();
        assert_eq!(counts, [1, 2]);
        let first = seq.tracks_of(TrackKind::Audio).nth(1).unwrap().clips()[0].clone();
        assert_eq!(first.timeline_start, Time::ZERO, "under the picture");
        // Picture and sound of the shot are linked.
        let v = seq.tracks_of(TrackKind::Video).next().unwrap().clips()[0].id;
        assert_eq!(seq.linked(v).len(), 2);
    }

    fn track(p: &Project, kind: TrackKind, index: usize) -> TrackId {
        let mut tracks = p.sequence(0).unwrap().tracks_of(kind);
        tracks.nth(index).unwrap().id()
    }

    /// The tracks with the clips that dropping one with `streams` adds, 1 s in, and what is said
    /// about its sound.
    fn dropped(
        p: &Project,
        streams: Streams,
        onto: Onto,
    ) -> Result<(Vec<String>, Option<String>), String> {
        let mut p = Project::from_json(&p.to_json().unwrap()).unwrap();
        let part = (streams, media(&mut p, "new.mov"));
        let at = Place::Overwrite(Time::from_secs_int(1));
        let planned = placement_onto(&p, 0, Vec::new(), &[part], onto, at);
        let planned = planned.map_err(|(_, why)| why)?;
        let made = p.apply(0, one_step(planned.edits).unwrap());
        let made = made.map_err(|e| e.to_string())?;
        let seq = p.sequence(0).unwrap();
        let on = |c: &ClipId| crate::names::track_label(seq, seq.track_of(*c).unwrap().id());
        Ok((made.clips.iter().map(on).collect(), planned.sound))
    }

    #[test]
    fn a_track_takes_the_picture_or_the_sound_dropped_on_it() {
        use TrackKind::{Audio, Video};
        let mut p = crate::demo::empty();
        let on = |p: &Project, s, (kind, index)| {
            let (tracks, elsewhere) = dropped(p, s, Onto::Track(track(p, kind, index)))?;
            Ok::<_, String>((tracks.join(" "), elsewhere))
        };
        let beside = |tracks: &str| Ok((tracks.to_string(), None));
        let on_other = |tracks: &str, sound: &str| Ok((tracks.to_string(), Some(sound.into())));
        assert_eq!(on(&p, BOTH, (Video, 0)), beside("V1 A1"));
        assert_eq!(on(&p, BOTH, (Video, 1)), beside("V2 A2"));
        assert_eq!(on(&p, PICTURE, (Video, 1)), beside("V2"));
        // Music has no picture for a video track: it goes where the commands put it.
        assert_eq!(on(&p, SOUND, (Video, 0)), on_other("A2", "A2"));
        for index in [0, 1] {
            let label = format!("A{}", index + 1);
            for s in [BOTH, SOUND] {
                assert_eq!(on(&p, s, (Audio, index)), beside(&label));
            }
        }
        let silent = on(&p, PICTURE, (Audio, 0));
        assert_eq!(silent, Err("it has no sound".to_string()));
        // The sound finds another track, but the one under the pointer stays the one meant.
        lock(&mut p, Audio, 1);
        assert_eq!(on(&p, BOTH, (Video, 1)), on_other("V2 A1", "A1"));
        let refused = on(&p, SOUND, (Audio, 1)).unwrap_err();
        assert!(refused.contains("locked"), "{refused}");
        // Never without its sound.
        lock(&mut p, Audio, 0);
        assert_eq!(
            on(&p, BOTH, (Video, 1)),
            on_other("V2 A3", "a new track, A3")
        );
        lock(&mut p, Video, 0);
        for s in [PICTURE, BOTH] {
            let refused = on(&p, s, (Video, 0)).unwrap_err();
            assert!(refused.contains("locked"), "{refused}");
        }
    }

    /// Music under the picture is the normal case: the sound of a clip put over it, by a drop
    /// or a command, leaves it whole.
    #[test]
    fn sound_makes_way_for_music() {
        use TrackKind::{Audio, Video};
        let mut p = crate::demo::empty();
        let (shot, song) = (media(&mut p, "shot.mov"), media(&mut p, "song.wav"));
        let (v1, v2) = (track(&p, Video, 0), track(&p, Video, 1));
        for part in [(BOTH, shot), (SOUND, song)] {
            let edits = placement(p.sequence(0).unwrap(), &[part], None, Place::Append).unwrap();
            p.apply(0, one_step(edits).unwrap()).unwrap();
        }
        let on = |p: &Project, onto| {
            let (tracks, elsewhere) = dropped(p, BOTH, onto).unwrap();
            (tracks.join(" "), elsewhere)
        };
        let new_a3 = Some("a new track, A3".to_string());
        // The shot goes, and its sound with it.
        assert_eq!(on(&p, Onto::Track(v1)), ("V1 A1".to_string(), None));
        assert_eq!(on(&p, Onto::Free), ("V1 A1".to_string(), None));
        // The song on A2 and the shot's sound on A1 stay.
        let above = ("V2 A3".to_string(), new_a3);
        assert_eq!(on(&p, Onto::Track(v2)), above);
        assert_eq!(on(&p, Onto::NewTrack(Video)), ("V3 A3".to_string(), None));
        lock(&mut p, Video, 0);
        assert_eq!(on(&p, Onto::Free), above, "the command, with V1 locked");
        // A song is meant to go over the one there, as a command and on its track.
        let a2 = Onto::Track(track(&p, Audio, 1));
        for onto in [Onto::Free, a2] {
            assert_eq!(dropped(&p, SOUND, onto).unwrap().0, ["A2"]);
        }
        // Over a picture nobody points at the song there.
        assert_eq!(dropped(&p, SOUND, Onto::Track(v2)).unwrap().0, ["A3"]);
        // With the sound finished and locked, a command gives a new clip a track of its own, as a
        // drop does. Music alone has nowhere to go, and neither has a picture.
        for index in [0, 1] {
            lock(&mut p, Audio, index);
        }
        let above = ("V2 A3".to_string(), Some("a new track, A3".to_string()));
        for onto in [Onto::Free, Onto::Track(v2)] {
            assert_eq!(on(&p, onto), above);
        }
        let refused = |p: &Project, s| dropped(p, s, Onto::Free).unwrap_err();
        assert_eq!(refused(&p, SOUND), "every audio track is locked");
        lock(&mut p, Video, 1);
        for s in [BOTH, PICTURE] {
            assert_eq!(refused(&p, s), "every video track is locked");
        }
    }

    /// Nobody would hear sound on a muted track, and unmuted later it would be a surprise: it
    /// goes there only beside its picture, or where the person points.
    #[test]
    fn sound_finds_no_way_to_a_muted_track_by_itself() {
        use TrackKind::{Audio, Video};
        let mut p = crate::demo::empty();
        let (kind, index) = (Audio, None);
        p.apply(0, Edit::AddTrack { kind, index }).unwrap();
        let (v1, v2) = (track(&p, Video, 0), track(&p, Video, 1));
        let song = media(&mut p, "song.wav");
        let edits = placement(
            p.sequence(0).unwrap(),
            &[(SOUND, song)],
            None,
            Place::Append,
        );
        p.apply(0, one_step(edits.unwrap()).unwrap()).unwrap();
        let mute = |p: &mut Project, muted: [bool; 3]| {
            for (i, muted) in muted.into_iter().enumerate() {
                let track = track(p, Audio, i);
                let flags = TrackFlags {
                    muted,
                    ..TrackFlags::default()
                };
                p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
            }
        };
        let on = |p: &Project, s, onto| {
            let (tracks, elsewhere) = dropped(p, s, onto).unwrap();
            (tracks.join(" "), elsewhere)
        };
        let to = |tracks: &str, elsewhere: Option<&str>| {
            (tracks.to_string(), elsewhere.map(str::to_string))
        };
        // The song is on A2, so V2's sound has to go elsewhere.
        assert_eq!(on(&p, BOTH, Onto::Track(v2)), to("V2 A1", Some("A1")));
        mute(&mut p, [true, false, false]);
        assert_eq!(on(&p, BOTH, Onto::Track(v2)), to("V2 A3", Some("A3")));
        assert_eq!(on(&p, SOUND, Onto::Track(v2)).0, "A3");
        for onto in [Onto::Free, Onto::Track(v1)] {
            assert_eq!(on(&p, BOTH, onto), to("V1 A1", None), "beside the picture");
        }
        mute(&mut p, [true, false, true]);
        let new = "a new track, A4";
        assert_eq!(on(&p, BOTH, Onto::Track(v2)), to("V2 A4", Some(new)));
        assert_eq!(on(&p, SOUND, Onto::Track(v2)).0, "A4");
        let a3 = Onto::Track(track(&p, Audio, 2));
        assert_eq!(on(&p, BOTH, a3), to("A3", None), "pointed at");
        // The commands put music on a track of its own, on a muted one only if there is no other.
        assert_eq!(on(&p, SOUND, Onto::Free).0, "A2");
        mute(&mut p, [false, true, false]);
        assert_eq!(on(&p, SOUND, Onto::Free).0, "A3");
        mute(&mut p, [false, true, true]);
        assert_eq!(on(&p, SOUND, Onto::Free).0, "A2");
    }

    /// Append goes the same way, which has no sound in its way: only locked and muted tracks.
    #[test]
    fn append_passes_over_muted_tracks() {
        use TrackKind::{Audio, Video};
        let mut p = crate::demo::empty();
        let (kind, index) = (Audio, None);
        p.apply(0, Edit::AddTrack { kind, index }).unwrap();
        let shot = media(&mut p, "shot.mov");
        lock(&mut p, Audio, 0);
        let appended = |p: &Project| {
            let parts = [(BOTH, shot.clone())];
            let planned = placement_onto(p, 0, Vec::new(), &parts, Onto::Free, Place::Append);
            let planned = planned.unwrap();
            let (seq, made) = p.preview(0, &one_step(planned.edits).unwrap()).unwrap();
            let on = |c: &ClipId| crate::names::track_label(&seq, seq.track_of(*c).unwrap().id());
            let on: Vec<String> = made.clips.iter().map(on).collect();
            (on.join(" "), planned.sound)
        };
        let to = |tracks: &str, on: &str| (tracks.to_string(), Some(on.to_string()));
        assert_eq!(appended(&p), to("V1 A2", "A2"));
        for (index, there) in [(1, to("V1 A3", "A3")), (2, to("V1 A4", "a new track, A4"))] {
            let track = track(&p, Audio, index);
            let flags = TrackFlags {
                muted: true,
                ..TrackFlags::default()
            };
            p.apply(0, Edit::SetTrackFlags { track, flags }).unwrap();
            assert_eq!(appended(&p), there);
        }
        lock(&mut p, Video, 0);
        assert_eq!(appended(&p), ("V2 A2".to_string(), None), "of its number");
    }

    /// Clips on a new video track replace nothing: not the sound of what is under them.
    #[test]
    fn a_new_track_is_part_of_the_drop() {
        use TrackKind::{Audio, Video};
        let clips = |p: &Project, kind| -> Vec<usize> {
            let tracks = p.sequence(0).unwrap().tracks_of(kind);
            tracks.map(|t| t.clips().len()).collect()
        };
        let drop = |p: &mut Project, parts: &[(Streams, NewClip)], kind| {
            let at = Place::Overwrite(Time::from_secs_int(1));
            let planned = placement_onto(p, 0, Vec::new(), parts, Onto::NewTrack(kind), at);
            let edit = one_step(planned.unwrap().edits).unwrap();
            let (seen, _) = p.preview(0, &edit).unwrap();
            p.apply(0, edit).unwrap();
            assert_eq!(p.sequence(0).unwrap(), &seen, "shown as it is dropped");
            assert_eq!(p.undo_label(), Some("Overwrite"));
        };
        let mut p = crate::demo::empty();
        let (a, b) = (media(&mut p, "a.mov"), media(&mut p, "b.mov"));
        let before = p.sequence(0).unwrap().clone();
        assert_eq!(
            (clips(&p, Video), clips(&p, Audio)),
            (vec![0; 2], vec![0; 2])
        );
        drop(&mut p, &[(BOTH, a.clone()), (PICTURE, b.clone())], Video);
        assert_eq!(clips(&p, Video), [0, 0, 2]);
        assert_eq!(clips(&p, Audio), [1, 0], "the sound where there is room");
        // A silent one needs none.
        drop(&mut p, &[(PICTURE, b)], Video);
        assert_eq!(clips(&p, Video), [0, 0, 2, 1]);
        assert_eq!(clips(&p, Audio), [1, 0]);
        drop(&mut p, &[(SOUND, a.clone())], Audio);
        assert_eq!(clips(&p, Audio), [1, 0, 1]);
        for (audio, why) in [
            (&[1, 1, 1][..], "there is room on A2"),
            (&[1, 1, 1, 1], "with a track for the sound"),
        ] {
            drop(&mut p, &[(BOTH, a.clone())], Video);
            assert_eq!(clips(&p, Audio), audio, "{why}");
        }
        assert_eq!(clips(&p, Video), [0, 0, 2, 1, 1, 1]);
        // An audio track takes the sound alone.
        drop(&mut p, &[(BOTH, a.clone())], Audio);
        assert_eq!(clips(&p, Audio), [1; 5]);
        while p.sequence(0).unwrap().tracks().count() > before.tracks().count() {
            assert!(p.undo(), "each drop is one step");
        }
        assert_eq!(p.sequence(0).unwrap(), &before);
        // An audio track of its number that is there and empty is used.
        let video = track(&p, Video, 1);
        p.apply(0, Edit::RemoveTrack { track: video }).unwrap();
        drop(&mut p, &[(BOTH, a)], Video);
        assert_eq!(
            (clips(&p, Video), clips(&p, Audio)),
            (vec![0, 1], vec![0, 1])
        );
    }

    /// Several clips are one undo step, one after another, wherever they go.
    #[test]
    fn several_clips_follow_each_other() {
        for place in [
            Place::Append,
            Place::Insert(Time::from_secs_int(1)),
            Place::Overwrite(Time::from_secs_int(1)),
        ] {
            let mut p = crate::demo::empty();
            let (a, b) = (media(&mut p, "a.mov"), media(&mut p, "b.mov"));
            let seq = p.sequence(0).unwrap();
            let mut edits = placement(seq, &[(BOTH, a), (PICTURE, b)], None, place).unwrap();
            edits.insert(
                0,
                Edit::SetFrameRate {
                    rate: FrameRate::FPS_60,
                },
            );
            let edit = one_step(edits).unwrap();
            assert_ne!(edit.label(), "Change frame rate", "named after the clips");
            p.apply(0, edit).unwrap();
            let seq = p.sequence(0).unwrap();
            assert_eq!(seq.frame_rate(), FrameRate::FPS_60);
            let v1 = seq.tracks_of(TrackKind::Video).next().unwrap().clips();
            assert_eq!(v1.len(), 2);
            assert_eq!(v1[0].timeline_end(), v1[1].timeline_start);
            assert!(p.undo());
            let seq = p.sequence(0).unwrap();
            assert!(is_empty(seq) && seq.frame_rate() == FrameRate::FPS_24);
            assert_eq!(p.undo_label(), None);
        }
    }

    #[test]
    fn only_a_clip_that_can_be_used_is_placed() {
        let rate = FrameRate::FPS_24;
        let mut item = MediaItem {
            duration: Some(Time::from_seconds(fc_core::Rational::new(41, 40))),
            ..MediaItem::new(MediaId(1), "a.mov")
        };
        let part = placed_part(&item, Marks::default(), rate).unwrap();
        assert_eq!(part.duration, rate.time_of_frame(24), "whole frames");
        item.state = SourceState::Missing;
        assert!(
            placed_part(&item, Marks::default(), rate)
                .unwrap_err()
                .contains("relink")
        );
        item.state = SourceState::Checking;
        assert!(placed_part(&item, Marks::default(), rate).is_err());
        item.state = SourceState::Ready;
        item.duration = None;
        assert!(
            placed_part(&item, Marks::default(), rate)
                .unwrap_err()
                .contains("length")
        );
    }

    #[test]
    fn a_sequence_takes_the_nearest_rate_it_can_have() {
        let near = |n, d| sequence_rate_for(FrameRate::new(n, d));
        assert_eq!(near(24_000, 1001), FrameRate::new(24_000, 1001));
        assert_eq!(near(24, 1), FrameRate::FPS_24);
        assert_eq!(near(2998, 100), FrameRate::new(30_000, 1001));
        assert_eq!(near(60, 1), FrameRate::FPS_60);
        assert_eq!(near(240, 1), FrameRate::FPS_60);
        assert_eq!(near(15, 1), FrameRate::new(24_000, 1001));
    }
}
