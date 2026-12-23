//! Track headers and the track commands: which track the keyboard works on, names, adding and
//! deleting tracks, lock, mute and solo.

use fc_core::{ClipId, TrackId};
use fc_timeline::{Edit, Sequence, TrackFlags, TrackKind};
use gpui::{
    AnyElement, Context, Entity, Focusable, FontWeight, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Point, Styled, Subscription, Window, div, prelude::*, px,
};

use super::TimelineDrag;
use super::lanes::LaneTrack;
use crate::commands::{self, command_for};
use crate::icons::Icon;
use crate::notice::Notice;
use crate::theme::{Theme, mono_font};
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::text_input::{TextInput, TextInputEvent, TextModel};
use crate::ui::{TEXT_SMALL, TEXT_XS, icon_toggle, tooltip};
use crate::workspace::{Workspace, one_step};

/// The longest track name.
const NAME_CHARS: usize = 64;
/// How a clip looks on a track that is not seen or heard.
pub(super) const OFF: f32 = 0.45;

/// Headers narrower than this show the track's ID only.
const NAMES_FROM: f32 = 140.0;

const LAST_TRACK: &str = "A timeline keeps at least one video and one audio track.";

/// A track's name being typed.
pub struct Renaming {
    pub(super) track: TrackId,
    input: Entity<TextInput>,
    _events: Subscription,
}

impl std::fmt::Debug for Renaming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Renaming({})", self.track)
    }
}

/// Whether `track` can go: a timeline keeps one track of each kind.
fn deletable(seq: &Sequence, track: TrackId) -> bool {
    seq.track(track)
        .is_some_and(|t| seq.tracks_of(t.kind()).count() > 1)
}

/// The tracks without clips that can go: of a kind with no clips at all, its first track stays.
fn empty_tracks(seq: &Sequence) -> Vec<TrackId> {
    [TrackKind::Video, TrackKind::Audio]
        .into_iter()
        .flat_map(|kind| {
            let all_empty = seq.tracks_of(kind).all(|t| t.clips().is_empty());
            seq.tracks_of(kind)
                .filter(|t| t.clips().is_empty())
                .skip(usize::from(all_empty))
        })
        .map(|t| t.id())
        .collect()
}

/// The track above (or below) `track` as the timeline shows them: V2 above V1 above A1.
fn neighbor(seq: &Sequence, track: TrackId, above: bool) -> Option<TrackId> {
    let shown: Vec<TrackId> = super::lanes::top_to_bottom(seq).map(|t| t.id()).collect();
    let i = shown.iter().position(|t| *t == track)?;
    let next = if above { i.checked_sub(1)? } else { i + 1 };
    shown.get(next).copied()
}

/// The scroll offset nearest `scroll` that shows a row from `top`, `height` tall, in a view
/// `view` tall (its top, when it doesn't fit).
fn revealed(scroll: f32, top: f32, height: f32, view: f32) -> f32 {
    scroll.clamp((top + height - view).min(top), top)
}

/// What a typed name becomes: none when it is empty.
fn typed_name(text: &str) -> Option<String> {
    let name = text.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn clips_text(n: usize) -> String {
    match n {
        1 => "1 clip".to_string(),
        n => format!("{n} clips"),
    }
}

/// Whether the clips of a track with `flags` are neither seen nor heard; `any_solo`: a track
/// of its kind is soloed.
pub(super) fn is_off(flags: TrackFlags, any_solo: bool) -> bool {
    flags.muted || (any_solo && !flags.solo)
}

impl Workspace {
    /// The track commands without a selection work on: the one the user last worked on, else
    /// V1.
    pub(crate) fn focus_track(&self) -> Option<TrackId> {
        let seq = self.sequence();
        self.tl
            .edit
            .focus
            .filter(|t| seq.track(*t).is_some())
            .or_else(|| seq.tracks_of(TrackKind::Video).next().map(|t| t.id()))
    }

    /// The keyboard goes to the track of a clip that was selected.
    pub(crate) fn focus_track_of(&mut self, clip: ClipId, cx: &mut Context<Self>) {
        if let Some(track) = self.sequence().track_of(clip).map(|t| t.id()) {
            self.set_focus_track(track, cx);
        }
    }

    /// Makes `track` the one commands without a selection work on.
    pub(crate) fn set_focus_track(&mut self, track: TrackId, cx: &mut Context<Self>) {
        if self.focus_track() != Some(track) {
            cx.notify();
        }
        self.tl.edit.focus = Some(track);
    }

    fn focus_neighbor(&mut self, above: bool, cx: &mut Context<Self>) {
        let next = self
            .focus_track()
            .and_then(|t| neighbor(self.sequence(), t, above));
        if let Some(track) = next {
            self.set_focus_track(track, cx);
            self.reveal_track(track);
        }
    }

    /// Scrolls the tracks up or down the least that shows all of `track`.
    fn reveal_track(&mut self, track: TrackId) {
        let mut top = 0.0;
        for (id, _, height) in self.rows() {
            if id == track {
                self.tl.scroll_y = revealed(self.tl.scroll_y, top, height, self.tl.view_h);
                return;
            }
            top += height;
        }
    }

    pub fn focus_track_above(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(true, cx);
    }

    pub fn focus_track_below(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(false, cx);
    }

    pub fn add_video_track(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.add_track(TrackKind::Video, None, cx);
    }

    pub fn add_audio_track(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.add_track(TrackKind::Audio, None, cx);
    }

    /// Adds a track next to the focus track, away from the timeline's middle: above a video
    /// track, below an audio track.
    fn add_track_here(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let seq = self.sequence();
        let Some((kind, id)) = self
            .focus_track()
            .and_then(|t| seq.track(t))
            .map(|t| (t.kind(), t.id()))
        else {
            return;
        };
        let index = seq.tracks_of(kind).position(|t| t.id() == id);
        self.add_track(kind, index.map(|i| i + 1), cx);
    }

    fn add_track(&mut self, kind: TrackKind, index: Option<usize>, cx: &mut Context<Self>) {
        let created = self.apply_edit(Edit::AddTrack { kind, index }, cx);
        if let Some(track) = created.and_then(|c| c.track) {
            self.set_focus_track(track, cx);
            self.reveal_track(track);
        }
    }

    /// Deletes the focus track with its clips, and says so when it had any.
    pub fn delete_track(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(track) = self.focus_track() else {
            return;
        };
        let seq = self.sequence();
        if !deletable(seq, track) {
            return self.show_message(LAST_TRACK, true, cx);
        }
        let title = self.track_title(track);
        let clips = seq.track(track).map_or(0, |t| t.clips().len());
        // The keyboard goes on with the track that takes its place.
        let next = neighbor(seq, track, false)
            .filter(|t| seq.track(*t).map(|t| t.kind()) == seq.track(track).map(|t| t.kind()))
            .or_else(|| neighbor(seq, track, true));
        if self.apply_edit(Edit::RemoveTrack { track }, cx).is_none() {
            return;
        }
        self.tl.edit.focus = next;
        if clips > 0 {
            let text = format!("Deleted {title} with {}.", clips_text(clips));
            self.show_notice(Notice::info(text).with_action("Undo", Workspace::undo), cx);
        }
    }

    /// Deletes every track without clips, as one undo step, keeping one of each kind.
    pub fn delete_empty_tracks(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let tracks = empty_tracks(self.sequence());
        let n = tracks.len();
        let edits = tracks
            .into_iter()
            .map(|track| Edit::RemoveTrack { track })
            .collect();
        let Some(edit) = one_step(edits) else {
            return self.show_message("No empty tracks to delete.", false, cx);
        };
        if self.apply_edit(edit, cx).is_some() {
            let text = match n {
                1 => "Deleted 1 empty track.".to_string(),
                n => format!("Deleted {n} empty tracks."),
            };
            self.show_notice(Notice::info(text).with_action("Undo", Workspace::undo), cx);
        }
    }

    fn change_focus_flags(&mut self, set: fn(&mut TrackFlags), cx: &mut Context<Self>) {
        let found = self.focus_track().and_then(|t| self.sequence().track(t));
        if let Some((track, mut flags)) = found.map(|t| (t.id(), t.flags())) {
            set(&mut flags);
            self.set_track_flags(track, flags, cx);
        }
    }

    pub fn toggle_track_lock(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_focus_flags(|f| f.locked = !f.locked, cx);
    }

    pub fn toggle_track_mute(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_focus_flags(|f| f.muted = !f.muted, cx);
    }

    pub fn toggle_track_solo(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.change_focus_flags(|f| f.solo = !f.solo, cx);
    }

    /// Turns the focus track's name into a text field.
    pub fn rename_track(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(track) = self.focus_track() else {
            return;
        };
        // From a double click on another track's name, the field hears too late that the
        // keyboard left it.
        if let Some(typed) = self.tl.edit.renaming.take() {
            let name = typed_name(typed.input.read(cx).text());
            self.name_track(typed.track, name, cx);
        }
        let name = self
            .sequence()
            .track(track)
            .and_then(|t| t.name())
            .unwrap_or_default()
            .to_string();
        let model = TextModel::new(name, false).with_max_chars(NAME_CHARS);
        let input = cx.new(|cx| TextInput::new(model, window, cx).named("Track name"));
        let events = cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
            this.renaming_event(track, event, window, cx)
        });
        input.update(cx, |i, cx| i.focus_all(window, cx));
        self.tl.edit.renaming = Some(Renaming {
            track,
            input,
            _events: events,
        });
        self.reveal_track(track);
        cx.notify();
    }

    /// `Enter` or a click elsewhere names the track, `Esc` leaves the name it had.
    fn renaming_event(
        &mut self,
        track: TrackId,
        event: &TextInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let renamed = match event {
            TextInputEvent::Commit(text) => Some(typed_name(text)),
            TextInputEvent::Cancel => None,
            TextInputEvent::Step(_) | TextInputEvent::Changed => return,
        };
        let Some(renaming) = self.tl.edit.renaming.take_if(|r| r.track == track) else {
            return;
        };
        // A click elsewhere already moved the keyboard there.
        if renaming.input.focus_handle(cx).is_focused(window) {
            window.focus(&self.editor_focus, cx);
        }
        cx.notify();
        if let Some(name) = renamed {
            self.name_track(track, name, cx);
        }
    }

    fn name_track(&mut self, track: TrackId, name: Option<String>, cx: &mut Context<Self>) {
        let was = self.sequence().track(track).map(|t| t.name());
        if was.is_some_and(|was| was != name.as_deref()) {
            self.apply_edit(Edit::RenameTrack { track, name }, cx);
        }
    }

    fn header_pressed(
        &mut self,
        track: TrackId,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_focus_track(track, cx);
        if e.button == MouseButton::Right {
            self.track_menu(track, e.position, window, cx);
        }
        cx.stop_propagation();
    }

    /// Right-click on a header: what can be done to its track. The rows are the track
    /// commands, which work on the focus track.
    fn track_menu(
        &mut self,
        track: TrackId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let seq = self.sequence();
        let Some((kind, flags)) = seq.track(track).map(|t| (t.kind(), t.flags())) else {
            return;
        };
        let mac = self.is_mac(cx);
        let row = |label: &'static str, cmd| MenuItem::command(label, cmd, mac);
        let video = kind == TrackKind::Video;
        let add = MenuItem {
            run: Some(Workspace::add_track_here),
            ..row(
                if video {
                    "Add video track above"
                } else {
                    "Add audio track below"
                },
                None,
            )
        };
        let mut delete = row("Delete track", command_for::<commands::DeleteTrack>());
        if !deletable(seq, track) {
            delete = delete.disabled(LAST_TRACK);
        }
        let mute = match (video, flags.muted) {
            (true, false) => "Hide",
            (true, true) => "Show",
            (false, false) => "Mute",
            (false, true) => "Unmute",
        };
        let rows = vec![
            MenuRow::Item(row("Rename", command_for::<commands::RenameTrack>())),
            MenuRow::Item(add),
            MenuRow::Item(delete),
            MenuRow::Separator,
            MenuRow::Item(row(
                if flags.locked { "Unlock" } else { "Lock" },
                command_for::<commands::ToggleTrackLock>(),
            )),
            MenuRow::Item(row(mute, command_for::<commands::ToggleTrackMute>())),
            MenuRow::Item(
                row("Solo", command_for::<commands::ToggleTrackSolo>()).checked(flags.solo),
            ),
        ];
        self.open_menu(rows, at, window, cx);
    }

    pub(super) fn render_track_header(
        &self,
        track: &LaneTrack,
        height: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (id, kind, flags) = (track.id, track.kind, track.flags);
        let mac = self.is_mac(cx);
        let focused = self.focus_track() == Some(id);
        // A clip dragged here from another track.
        let target = matches!(
            &self.tl.drag,
            Some(TimelineDrag::Move { track, target, active: true, .. })
                if target == &id && target != track
        );
        let label = track.label.clone();
        let flag_button = move |name: &'static str,
                                glyph: Icon,
                                on: bool,
                                tip: &'static str,
                                set: fn(&mut TrackFlags),
                                theme: &Theme,
                                cx: &mut Context<Self>| {
            icon_toggle((name, id.0), glyph, on, theme)
                .size(px(22.))
                // Every track has the same buttons.
                .aria_label(format!("{tip} {label}"))
                .tooltip(tooltip(tip, None))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut f = flags;
                    set(&mut f);
                    this.set_track_flags(id, f, cx);
                }))
        };
        let (mute_glyph, mute_tip) = match (kind, flags.muted) {
            (TrackKind::Video, false) => (Icon::Eye, "Hide track"),
            (TrackKind::Video, true) => (Icon::EyeOff, "Show track"),
            (TrackKind::Audio, false) => (Icon::Speaker, "Mute track"),
            (TrackKind::Audio, true) => (Icon::SpeakerOff, "Unmute track"),
        };
        // Solo is an audio habit; a video track shows it only while it is on, to turn it off.
        let solo = kind == TrackKind::Audio || flags.solo;
        let renaming = self.tl.edit.renaming.as_ref().filter(|r| r.track == id);
        let named = self.track_header_width() >= NAMES_FROM;
        // A narrow header has room for the name field or the buttons.
        let buttons = named || renaming.is_none();
        let mut id_label = Some(
            div()
                .w(px(22.))
                .flex_none()
                .font(mono_font())
                .text_size(px(TEXT_XS))
                .text_color(if focused { theme.text } else { theme.text_dim })
                .child(track.label.clone()),
        );
        let name: AnyElement = match renaming {
            Some(r) => div()
                .flex_1()
                .min_w_0()
                .ml(px(2.))
                .mr_1()
                .h(px(20.))
                .child(r.input.clone())
                .into_any_element(),
            None => {
                let hover = theme.hover;
                let tip = match &track.name {
                    Some(name) if !named => format!("{name}. Double-click to rename"),
                    _ => "Double-click to rename".to_string(),
                };
                div()
                    .id(("track-name", id.0))
                    .flex_1()
                    .min_w_0()
                    .h(px(22.))
                    .flex()
                    .items_center()
                    .rounded(px(3.))
                    .hover(move |s| s.bg(hover))
                    // Without the name, the ID is what to point at and double-click.
                    .map(|d| match id_label.take_if(|_| !named) {
                        Some(id_label) => d.child(id_label),
                        None => d.px_1(),
                    })
                    // Not over the header's own menu.
                    .when(self.menu.is_none(), |d| {
                        d.tooltip(tooltip(
                            tip,
                            command_for::<commands::RenameTrack>()
                                .and_then(|c| commands::shortcut(c, mac)),
                        ))
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                            this.header_pressed(id, e, window, cx);
                            if e.click_count >= 2 {
                                this.rename_track(window, cx);
                            }
                        }),
                    )
                    .children(track.name.clone().filter(|_| named).map(|name| {
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(TEXT_SMALL))
                            .text_color(theme.text_muted)
                            .child(name)
                    }))
                    .into_any_element()
            }
        };
        div()
            .id(("track-header", id.0))
            .relative()
            .h(px(height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(1.))
            .pl(px(10.))
            .pr_1()
            .border_b_1()
            .border_color(theme.border_soft)
            .bg(theme.panel)
            .when(target, |d| d.bg(theme.accent_soft))
            .when(focused, |d| {
                d.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(theme.accent),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e, window, cx| this.header_pressed(id, e, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, e, window, cx| this.header_pressed(id, e, window, cx)),
            )
            .children(id_label)
            .child(name)
            .when(buttons, |d| {
                d.child(flag_button(
                    "lock",
                    Icon::Lock,
                    flags.locked,
                    if flags.locked {
                        "Unlock track"
                    } else {
                        "Lock track"
                    },
                    |f| f.locked = !f.locked,
                    theme,
                    cx,
                ))
                .child(flag_button(
                    "mute",
                    mute_glyph,
                    flags.muted,
                    mute_tip,
                    |f| f.muted = !f.muted,
                    theme,
                    cx,
                ))
            })
            .when(buttons && solo, |d| {
                d.child(flag_button(
                    "solo",
                    Icon::Headphones,
                    flags.solo,
                    "Solo track",
                    |f| f.solo = !f.solo,
                    theme,
                    cx,
                ))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::{FrameRate, Time};
    use fc_timeline::{Generator, Placement, Project};

    /// V3, V2, V1, A1, A2 with a color clip on V2.
    fn project() -> (Project, Vec<TrackId>) {
        let mut p = Project::new();
        let seq = p.add_sequence("S", FrameRate::FPS_24);
        let mut add = |kind| {
            let made = p.apply(seq, Edit::AddTrack { kind, index: None }).unwrap();
            made.track.unwrap()
        };
        let (v1, v2, v3) = (
            add(TrackKind::Video),
            add(TrackKind::Video),
            add(TrackKind::Video),
        );
        let (a1, a2) = (add(TrackKind::Audio), add(TrackKind::Audio));
        p.apply(
            seq,
            Edit::PlaceGenerator {
                tracks: vec![v2],
                placement: Placement::Overwrite(Time::ZERO),
                generator: Generator::solid_color([0.0; 3]),
                duration: Time::from_secs_int(1),
            },
        )
        .unwrap();
        (p, vec![v3, v2, v1, a1, a2])
    }

    #[test]
    fn the_keyboard_walks_the_tracks_as_they_are_shown() {
        let (p, shown) = project();
        let seq = p.sequence(0).unwrap();
        for pair in shown.windows(2) {
            assert_eq!(neighbor(seq, pair[1], true), Some(pair[0]));
            assert_eq!(neighbor(seq, pair[0], false), Some(pair[1]));
        }
        assert_eq!(neighbor(seq, shown[0], true), None);
        assert_eq!(neighbor(seq, shown[4], false), None);
        assert_eq!(neighbor(seq, TrackId(9999), false), None);
    }

    /// Of each kind one track always stays, whether deleted one by one or all empty ones.
    #[test]
    fn one_track_of_each_kind_stays() {
        let (mut p, shown) = project();
        let seq = p.sequence(0).unwrap();
        assert!(shown.iter().all(|t| deletable(seq, *t)));
        // V2 has a clip, so V1 and V3 go; both audio tracks are empty, so A1 stays.
        let empty = empty_tracks(seq);
        assert_eq!(empty, [shown[2], shown[0], shown[4]]);
        for track in empty {
            p.apply(0, Edit::RemoveTrack { track }).unwrap();
        }
        let seq = p.sequence(0).unwrap();
        let left: Vec<TrackId> = seq.tracks().map(|t| t.id()).collect();
        assert_eq!(left, [shown[1], shown[3]]);
        assert!(left.iter().all(|t| !deletable(seq, *t)));
        assert!(empty_tracks(seq).is_empty());
        assert!(!deletable(seq, TrackId(9999)));
    }

    #[test]
    fn the_focus_track_scrolls_into_view() {
        assert_eq!(revealed(0.0, 0.0, 40.0, 100.0), 0.0);
        assert_eq!(revealed(0.0, 80.0, 40.0, 100.0), 20.0, "down to its end");
        assert_eq!(revealed(90.0, 40.0, 40.0, 100.0), 40.0, "up to its top");
        assert_eq!(revealed(30.0, 40.0, 40.0, 100.0), 30.0, "in view: as it is");
        assert_eq!(
            revealed(0.0, 40.0, 40.0, 20.0),
            40.0,
            "taller than the view"
        );
    }

    #[test]
    fn names_notices_and_what_is_off() {
        assert_eq!(typed_name("  Titles "), Some("Titles".to_string()));
        assert_eq!(typed_name("  "), None, "empty clears the name");
        assert_eq!(clips_text(1), "1 clip");
        assert_eq!(clips_text(3), "3 clips");
        let flags = |muted, solo| TrackFlags {
            muted,
            solo,
            ..TrackFlags::default()
        };
        assert!(!is_off(flags(false, false), false));
        assert!(is_off(flags(true, false), false));
        assert!(is_off(flags(false, false), true), "another track is soloed");
        assert!(!is_off(flags(false, true), true));
        assert!(is_off(flags(true, true), true), "muted wins");
    }
}
