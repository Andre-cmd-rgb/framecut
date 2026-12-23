//! Placing clips from the media browser on the timeline: append, insert and overwrite.
//!
//! Which tracks a clip goes to follows from what it has: a picture goes to the first video
//! track that isn't locked and its sound, linked, to the audio track of the same number; music
//! and voice go to audio tracks only, and a clip without sound leaves the audio tracks alone.
//! Nothing is dropped silently: if a clip's sound has nowhere to go, the edit is refused with
//! the reason.
//!
//! The first clip with a picture also sets the timeline's frame rate, in the same undo step,
//! unless the user chose one before ([`Workspace::choose_rate`]), which the project remembers.
//! Music or a title placed before it takes the rate from the first clip in the browser, if there
//! is one, and moves to the frames of the first shot's rate when that comes. So do the playhead
//! and the marks, and the timeline keeps the same time in view.

use fc_core::{ClipId, FrameRate, Rounding, Time, TrackId};
use fc_timeline::{Edit, NewClip, Sequence, Track, TrackKind};
use gpui::{ClickEvent, Context, Window};

use crate::commands;
use crate::media::{Marks, MediaItem, SourceState, whole_frames};
use crate::selection::TimelineSelection;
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

/// Which streams of a clip are placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Streams {
    pub video: bool,
    pub audio: bool,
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

/// The tracks a clip with `streams` goes to, or why there are none.
pub fn target_tracks(seq: &Sequence, streams: Streams) -> Result<Vec<TrackId>, &'static str> {
    let open = |kind| {
        seq.tracks_of(kind)
            .enumerate()
            .filter(|(_, t)| !t.flags().locked)
            .collect::<Vec<_>>()
    };
    let audio = open(TrackKind::Audio);
    let no_audio = || match seq.tracks_of(TrackKind::Audio).next() {
        Some(_) => "every audio track is locked",
        None => "there is no audio track",
    };
    if !streams.video {
        if !streams.audio {
            return Err("it has no picture or sound");
        }
        // Music gets a track of its own while there is one, so it doesn't land after the
        // last shot's sound.
        let own = audio.iter().find(|(i, t)| *i > 0 && is_free_sound(t, seq));
        let (_, track) = own.or_else(|| audio.first()).ok_or_else(no_audio)?;
        return Ok(vec![track.id()]);
    }
    let video = open(TrackKind::Video);
    let (number, picture) =
        video
            .first()
            .ok_or_else(|| match seq.tracks_of(TrackKind::Video).next() {
                Some(_) => "every video track is locked",
                None => "there is no video track",
            })?;
    let mut tracks = vec![picture.id()];
    if streams.audio {
        let same = audio.iter().find(|(i, _)| i == number);
        let (_, sound) = same.or_else(|| audio.first()).ok_or_else(no_audio)?;
        tracks.push(sound.id());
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

/// The edits that place `parts` one after another, with the tracks each goes to. A later clip
/// starts where the one before ended.
pub fn placement(
    seq: &Sequence,
    parts: &[(Streams, NewClip)],
    place: Place,
) -> Result<Vec<Edit>, &'static str> {
    let mut offset = Time::ZERO;
    let mut edits = Vec::with_capacity(parts.len());
    for (streams, clip) in parts {
        let tracks = target_tracks(seq, *streams)?;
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
        let items: Vec<MediaItem> = self
            .chosen_media()
            .into_iter()
            .filter_map(|id| self.media_item(id).cloned())
            .collect();
        if items.is_empty() {
            self.show_message("Select a clip in the media browser first", true, cx);
            return;
        }
        let verb = match place {
            Place::Append => "append",
            Place::Insert(_) => "insert",
            Place::Overwrite(_) => "place",
        };
        let new_rate = self.rate_from_first(&items);
        // The first shot fixes the rate also when it couldn't set it: said, or its motion would
        // only look wrong.
        let stays = rate_fixed_by(self.sequence()).filter(|_| {
            !has_shots(self.sequence())
                && items.iter().any(|m| m.has_video)
                && self.rate_of_first(&items).is_some()
        });
        let rate = new_rate.as_ref().map_or_else(|| self.rate(), |(r, _)| *r);
        let on_grid = |t| placed_at(t, rate, new_rate.as_ref().map(|(r, _)| *r));
        let place = match place {
            Place::Append => Place::Append,
            Place::Insert(at) => Place::Insert(on_grid(at)),
            Place::Overwrite(at) => Place::Overwrite(on_grid(at)),
        };
        let mut parts = Vec::with_capacity(items.len());
        for item in &items {
            let marks = self.marks.get(&item.id).copied().unwrap_or_default();
            let streams = Streams {
                video: item.has_video,
                audio: item.has_audio,
            };
            let part = placed_part(item, marks, rate).and_then(|clip| {
                // Checked per clip, to name the one that has nowhere to go.
                target_tracks(self.sequence(), streams).map(|_| (streams, clip))
            });
            match part {
                Ok(part) => parts.push(part),
                Err(why) => {
                    self.show_message(format!("Cannot {verb} {}: {why}", item.name), true, cx);
                    return;
                }
            }
        }
        let mut edits = match placement(self.sequence(), &parts, place) {
            Ok(edits) => edits,
            Err(why) => {
                self.show_message(format!("Cannot {verb}: {why}"), true, cx);
                return;
            }
        };
        if new_rate.is_some() {
            edits.insert(0, Edit::SetFrameRate { rate });
        }
        for item in &items {
            self.verify_when_opened(item.id);
        }
        let Some(edit) = one_step(edits) else {
            return;
        };
        let Some(created) = self.apply_edit(edit, cx) else {
            return;
        };
        self.show_placed(created.clips, cx);
        let what = match items.as_slice() {
            [one] => one.name.clone(),
            many => format!("{} clips", many.len()),
        };
        let done = match place {
            Place::Append => "Appended",
            Place::Insert(_) => "Inserted",
            Place::Overwrite(_) => "Placed",
        };
        let mut text = format!("{done} {what}");
        if let Some((rate, from)) = new_rate {
            let like = match items.as_slice() {
                [one] if one.has_video => "the clip".to_string(),
                _ => from,
            };
            text.push_str(&format!(
                " \u{b7} the timeline is {} now, like {like}",
                crate::timecode::rate_label(rate)
            ));
        } else if let Some(why) = stays {
            let rate = crate::timecode::rate_label(self.rate());
            text.push_str(&format!(" \u{b7} the timeline stays {rate} because {why}"));
        }
        self.show_message(text, false, cx);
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
    use fc_core::MediaId;
    use fc_timeline::{Project, TrackFlags};

    const BOTH: Streams = Streams {
        video: true,
        audio: true,
    };
    const PICTURE: Streams = Streams {
        video: true,
        audio: false,
    };
    const SOUND: Streams = Streams {
        video: false,
        audio: true,
    };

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
            let mut edits = placement(seq, &[(PICTURE, shot)], place).unwrap();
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
            let edits = placement(seq, &[part], Place::Append).unwrap();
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
            let mut edits = placement(seq, &[(BOTH, a), (PICTURE, b)], place).unwrap();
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
