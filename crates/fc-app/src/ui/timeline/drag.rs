//! Drags of clips and edges. A drag shows what it would do and applies exactly one edit when
//! it ends, so it is one undo step; cancelled, it leaves no trace.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use fc_core::{ClipId, Rounding, Time, TrackId};
use fc_timeline::{Edit, Sequence, TransitionId};
use gpui::{Context, Modifiers, MouseDownEvent, Pixels, Point, Window, px};

use super::DRAG_START_PX;
use super::edge::{EdgeDrag, EdgeKind};
use super::headers::Renaming;
use super::lanes::LaneTrack;
use super::media_drag::MediaDrag;
use super::move_drag::{Block, Blocked, landing};
use super::scrub::Scrub;
use super::tool_drag::ToolDrag;
use super::trim_view::TrimView;
use super::trims::EditMode;
use crate::edit_preview::PreviewCache;
use crate::selection::with_partners;
use crate::timescale::{TimeScale, snap_edges, snap_to, snap_to_frame};
use crate::workspace::Workspace;

#[derive(Debug, Clone, PartialEq)]
pub enum TimelineDrag {
    /// Scrubbing the playhead on the ruler or in empty lane space.
    Playhead,
    Move {
        clip: ClipId,
        start: Point<Pixels>,
        orig_start: Time,
        delta: Time,
        track: TrackId,
        target: TrackId,
        /// The clip and, with linked selection, its partners; with several selected, all of
        /// them.
        moving: Vec<ClipId>,
        /// The first start among them.
        first: Time,
        /// Those selected with it, when there are any.
        block: Option<Block>,
        active: bool,
    },
    Edge(EdgeDrag),
    /// A row of the Toolbox.
    Tool(ToolDrag),
    /// Clips from the media browser or the source viewer.
    Media(MediaDrag),
}

impl TimelineDrag {
    /// A clip, an edge, a tool or media is held (not the playhead).
    pub(super) fn edits(&self) -> bool {
        *self != TimelineDrag::Playhead
    }

    /// Other frames of the film are shown while it moves: the ones the playhead passes, or
    /// those at the edge of a trim, a roll or a slip ([`super::trim_view`]).
    pub(crate) fn shows_frames(&self) -> bool {
        match self {
            TimelineDrag::Playhead => true,
            TimelineDrag::Edge(drag) => {
                drag.active && !matches!(drag.kind, EdgeKind::Transition { .. })
            }
            TimelineDrag::Move { .. } | TimelineDrag::Tool(_) | TimelineDrag::Media(_) => false,
        }
    }
}

/// Where a clip is drawn while a drag previews a change.
#[derive(Debug, Clone, Copy)]
pub(super) struct Placement {
    pub track: TrackId,
    pub start: Time,
    pub duration: Time,
}

/// The sequence as an edit in progress would leave it: what the lanes draw until it ends.
#[derive(Debug)]
pub(super) struct Shown {
    pub seq: Sequence,
    pub tracks: Vec<Rc<LaneTrack>>,
}

/// What editing on the timeline keeps besides the drag itself.
#[derive(Debug, Default)]
pub struct EditUi {
    /// What the edit in progress would do, worked out once per frame-snapped change.
    preview: PreviewCache,
    /// What is dragged would do something else than what is shown: worked out when the next
    /// frame is drawn, however often the pointer moves before that.
    stale: bool,
    /// Its result, for edges and transitions (a moved clip is drawn over the project's).
    pub(super) shown: Option<Shown>,
    /// The clips it would add from the media browser, drawn as selected.
    pub(super) placed: Vec<ClipId>,
    /// Transitions it would remove, drawn as going.
    pub(super) removing: Vec<TransitionId>,
    /// Why it goes no further, while the pointer is past the limit.
    limit: Option<String>,
    /// What the dragged edge or clip snapped to.
    pub(super) snapped: Option<Time>,
    /// The heights of the strips for new tracks as they were last drawn.
    pub(super) strips: (f32, f32),
    /// Counts changes of the above, for the lanes' key.
    pub(super) revision: u64,
    /// What the drag snaps to, collected when it starts.
    pub(super) targets: Vec<Time>,
    /// What was in view when a clip or an edge was last moved with the pointer: the zoom and
    /// the horizontal scroll, and the vertical scroll.
    held_in: Option<(TimeScale, f32)>,
    /// Linked clips follow the drag: linked selection as it was when it started, so that it
    /// ends as it was shown.
    linked: bool,
    /// Cuts the last command could not use, by the clip before each, marked while its notice
    /// (this number) shows.
    pub(super) refused: Option<(u64, Vec<ClipId>)>,
    /// The track commands without a selection work on.
    pub(super) focus: Option<TrackId>,
    /// The track whose name is being typed.
    pub(super) renaming: Option<Renaming>,
    pub(super) mode: EditMode,
    /// Ctrl (Cmd) is held: an edge ripples in Select mode and only trims in Trim mode.
    pub(super) swap: bool,
    /// The playhead or the source viewer's position, while the mouse holds it.
    pub(super) scrub: Scrub,
    /// The trim the viewer shows.
    pub(crate) view: TrimView,
}

impl EditUi {
    /// Another project was opened: nothing kept here is about it.
    pub fn reset(&mut self) {
        *self = EditUi {
            revision: self.revision + 1,
            mode: self.mode,
            swap: self.swap,
            ..EditUi::default()
        };
    }

    /// Forgets the edit in progress: it ended.
    fn end(&mut self) {
        self.preview.clear();
        self.stale = false;
        self.shown = None;
        self.placed.clear();
        self.removing.clear();
        self.limit = None;
        self.snapped = None;
        self.targets.clear();
        self.held_in = None;
        self.strips = (0.0, 0.0);
        self.revision += 1;
    }

    /// What is dragged is somewhere else, where it snapped to `snapped`: what it would do there
    /// is worked out with the next frame. The count goes up now, as that is when the panels
    /// look whether to be drawn again.
    pub(super) fn moved_on(&mut self, snapped: Option<Time>) {
        self.snapped = snapped;
        self.stale = true;
        self.revision += 1;
    }

    /// Counts changes of what is shown, for the panels that show it.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether taking hold of an edge now would ripple.
    pub(super) fn ripples(&self) -> bool {
        (self.mode == EditMode::Trim) != self.swap
    }

    pub(super) fn set_limit(&mut self, limit: Option<String>) {
        self.limit = limit;
    }

    /// Why the edit in progress goes no further, for the status bar.
    pub fn limit(&self) -> Option<&str> {
        self.limit.as_deref()
    }
}

/// Where what the mouse took at `start` is, now that the timeline shows `now` and no longer
/// `was`; the pointer is `at`. All from the lanes' left edge. What `slips` inside its clip stays
/// as far as it was taken, in frames: it isn't a place on the timeline.
fn retaken(start: Pixels, at: Pixels, slips: bool, was: &TimeScale, now: &TimeScale) -> Pixels {
    let x = |p: Pixels| f64::from(f32::from(p));
    let start = if slips {
        x(at) - x(at - start) / was.px_per_frame * now.px_per_frame
    } else {
        now.x_from(was, x(start))
    };
    px(start as f32)
}

impl Workspace {
    /// What a dragged clip or edge snaps to: the edges of clips not in `except`, transitions
    /// not on them, the playhead, the timeline's marks and zero.
    pub(super) fn snap_targets(&self, except: &[ClipId]) -> Vec<Time> {
        let except: HashSet<ClipId> = except.iter().copied().collect();
        let mut v = vec![Time::ZERO, self.playhead];
        v.extend(self.timeline_marks.mark_in);
        v.extend(self.timeline_marks.mark_out);
        for track in self.sequence().tracks() {
            for c in track.clips().iter().filter(|c| !except.contains(&c.id)) {
                v.extend([c.timeline_start, c.timeline_end()]);
            }
            for tr in track.transitions() {
                if !except.contains(&tr.from)
                    && !except.contains(&tr.to)
                    && let Some(span) = track.transition_span(tr)
                {
                    v.extend([span.start, span.end]);
                }
            }
        }
        v
    }

    /// `clip` and, with linked selection, its partners.
    pub(super) fn group(&self, clip: ClipId) -> Vec<ClipId> {
        if self.tl.linked {
            self.sequence().linked(clip)
        } else {
            vec![clip]
        }
    }

    pub(super) fn start_clip_drag(
        &mut self,
        clip: ClipId,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let seq = self.sequence();
        let (Some(c), Some(track)) = (seq.clip(clip), seq.track_of(clip)) else {
            return;
        };
        if track.flags().locked {
            return;
        }
        let toggle = e.modifiers.shift || e.modifiers.control || e.modifiers.platform;
        // The first click of a double click selected the title.
        if e.click_count == 2 && !toggle && c.generator.as_ref().is_some_and(|g| g.is_title()) {
            self.edit_title_text(window, cx);
            return;
        }
        let group = self.group(clip);
        let (orig_start, track_id) = (c.timeline_start, track.id());
        self.select_clip(clip, toggle, cx);
        if !toggle && self.tl.edit.mode == EditMode::Trim {
            self.start_edge(EdgeKind::Slip { clip }, group, e, cx);
        } else if !toggle {
            let seq = self.sequence();
            let selected = self.selection.clips();
            let together = with_partners(seq, self.tl.linked, selected);
            let block = Block::new(seq, clip, &group, selected, &together);
            let moving = block.as_ref().map_or(group, |_| together);
            let starts = seq.clips_of(&moving).into_iter();
            let first = starts.map(|(_, c)| c.timeline_start).min();
            self.tl.edit.targets = self.snap_targets(&moving);
            self.tl.edit.linked = self.tl.linked;
            self.tl.edit.held_in = Some((self.tl.scale, self.tl.scroll_y));
            self.tl.drag = Some(TimelineDrag::Move {
                clip,
                start: e.position,
                orig_start,
                delta: Time::ZERO,
                track: track_id,
                target: track_id,
                moving,
                first: first.unwrap_or(orig_start),
                block,
                active: false,
            });
        }
    }

    /// Takes hold of an edge; `moving` are the clips it changes, whose own edges it does not
    /// snap to.
    pub(super) fn start_edge(
        &mut self,
        kind: EdgeKind,
        moving: Vec<ClipId>,
        e: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = EdgeDrag::new(kind, e.position.x, self.sequence()) else {
            return;
        };
        self.tl.edit.targets = self.snap_targets(&moving);
        self.tl.edit.linked = self.tl.linked;
        self.tl.edit.held_in = Some((self.tl.scale, self.tl.scroll_y));
        self.tl.drag = Some(TimelineDrag::Edge(drag));
        cx.notify();
    }

    pub fn timeline_drag_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        self.retake_held(pos);
        match self.tl.drag {
            None => {}
            Some(TimelineDrag::Playhead) => self.scrub_move(pos.x, modifiers, cx),
            Some(TimelineDrag::Move { .. }) => self.clip_drag_move(pos, modifiers, cx),
            Some(TimelineDrag::Edge(_)) => self.edge_drag_move(pos.x, modifiers, cx),
            Some(TimelineDrag::Tool(_)) => self.tool_drag_move(pos, modifiers, cx),
            Some(TimelineDrag::Media(_)) => self.media_drag_move(pos, modifiers, cx),
        }
    }

    fn clip_drag_move(&mut self, pos: Point<Pixels>, modifiers: Modifiers, cx: &mut Context<Self>) {
        let Some(TimelineDrag::Move {
            clip,
            start,
            orig_start,
            track,
            target,
            first,
            block,
            active,
            ..
        }) = &self.tl.drag
        else {
            return;
        };
        let rate = self.rate();
        let d = pos - *start;
        if !active && f32::from(d.x).abs() < DRAG_START_PX && f32::from(d.y).abs() < DRAG_START_PX {
            return;
        }
        let seq = self.sequence();
        let Some(c) = seq.clip(*clip) else { return };
        let frames = self.tl.scale.frames_for_dx(f64::from(f32::from(d.x)));
        let mut new_start = *orig_start + rate.time_of_frame(frames);
        let mut snapped = None;
        // Alt flips snapping while it is held.
        if self.tl.snapping != modifiers.alt {
            // The clip's own edges, then those of all that moves with it.
            let mut edges = vec![*orig_start, c.timeline_end()];
            edges.extend(block.iter().flat_map(|b| [b.start, b.end]));
            let moved = new_start - *orig_start;
            edges.iter_mut().for_each(|t| *t += moved);
            let threshold = self.snap_threshold();
            let hit = snap_edges(&edges, &self.tl.edit.targets, threshold);
            let by = hit.map_or(Time::ZERO, |(by, _)| by);
            new_start = snap_to_frame(new_start + by, rate, Rounding::Nearest);
            snapped = hit.map(|(_, target)| target);
        }
        // Nothing that moves may start before zero.
        let min_delta = -(*first - Time::ZERO);
        let mut delta = new_start - *orig_start;
        if delta < min_delta {
            (delta, snapped) = (min_delta, None);
        }
        let kind = seq.track(*track).map(|t| t.kind());
        let over = self.row_at_y(pos.y).filter(|(_, k)| Some(*k) == kind);
        let (new_target, blocked) = match (over, block) {
            (Some((id, _)), Some(block)) => match block.fits(seq, *track, id) {
                Ok(()) => (id, None),
                Err(why) => (*target, Some(why)),
            },
            (Some((id, _)), None) if !seq.track(id).is_some_and(|t| t.flags().locked) => (id, None),
            _ => (*target, None),
        };
        let Some(TimelineDrag::Move {
            delta: dl,
            target: tg,
            block,
            active: ac,
            ..
        }) = &mut self.tl.drag
        else {
            return;
        };
        let was = block
            .as_mut()
            .and_then(|b| std::mem::replace(&mut b.blocked, blocked));
        let changed = *dl != delta
            || *tg != new_target
            || !*ac
            || was != blocked
            || self.tl.edit.snapped != snapped;
        (*dl, *tg, *ac) = (delta, new_target, true);
        if changed {
            self.tl.edit.moved_on(snapped);
            cx.notify();
        }
    }

    /// Shows what the clips being moved would do there.
    fn preview_move(&mut self, cx: &mut Context<Self>) {
        let edit = self.drag_edit();
        self.preview_edit(edit.as_ref(), cx);
        let Some(TimelineDrag::Move { block, .. }) = &self.tl.drag else {
            return;
        };
        let why = block.as_ref().and_then(|b| b.blocked).map(|b| match b {
            Blocked::NoTrack => "Not every selected clip has a track to go to there.".to_string(),
            Blocked::Locked(id) => format!(
                "{} is locked. Unlock it to move the selected clips there.",
                crate::names::track_title(self.sequence(), id)
            ),
        });
        // What is in the way matters more than the track they don't reach.
        let ui = &mut self.tl.edit;
        ui.limit = ui.limit.take().or(why);
    }

    /// Works out what the clips, the tool or the media being dragged would do where they are
    /// now, if they moved since the last time. Called once per drawn frame: with thousands of
    /// clips it takes milliseconds, and a mouse moves many times between two frames.
    pub(crate) fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.tl.edit.stale) {
            return;
        }
        match &self.tl.drag {
            Some(TimelineDrag::Move { .. }) => self.preview_move(cx),
            Some(TimelineDrag::Tool(_)) => self.preview_tool(cx),
            Some(TimelineDrag::Media(_)) => self.preview_media(cx),
            Some(TimelineDrag::Playhead | TimelineDrag::Edge(_)) | None => {}
        }
    }

    /// The timeline moved under a clip or an edge the mouse holds (the wheel, a zoom, playback):
    /// what is held stays under the pointer. So a clip can be taken further than what is in
    /// view. Called once per drawn frame.
    pub(crate) fn follow_held_clip(&mut self, window: &Window, cx: &mut Context<Self>) {
        let view = (self.tl.scale, self.tl.scroll_y);
        if self.tl.edit.held_in.is_some_and(|was| was != view) {
            self.timeline_drag_move(window.mouse_position(), window.modifiers(), cx);
        }
    }

    /// Before a clip or an edge moves with the pointer, now at `pos`: where it was taken is
    /// somewhere else on the screen if the timeline scrolled or zoomed since. A move of the
    /// pointer can come before the next frame is drawn.
    fn retake_held(&mut self, pos: Point<Pixels>) {
        let (now, scroll_y) = (self.tl.scale, self.tl.scroll_y);
        let Some((was, _)) = self.tl.edit.held_in else {
            return;
        };
        let left = self.tl.lanes.get().left();
        let far = |d: Pixels| f32::from(d).abs() >= DRAG_START_PX;
        // Not before it is dragged: a click while the timeline still glides moves nothing.
        let (start, slips) = match &mut self.tl.drag {
            Some(TimelineDrag::Move { start, active, .. })
                if *active || far(pos.x - start.x) || far(pos.y - start.y) =>
            {
                (&mut start.x, false)
            }
            Some(TimelineDrag::Edge(drag)) if drag.active || far(pos.x - drag.start_x) => {
                let slips = matches!(drag.kind, EdgeKind::Slip { .. });
                (&mut drag.start_x, slips)
            }
            _ => return,
        };
        if was != now {
            *start = left + retaken(*start - left, pos.x - left, slips, &was, &now);
        }
        self.tl.edit.held_in = Some((now, scroll_y));
    }

    /// The edge follows the pointer as far as the model allows; past that it stays, and the
    /// status bar says why.
    fn edge_drag_move(&mut self, x: Pixels, modifiers: Modifiers, cx: &mut Context<Self>) {
        let rate = self.rate();
        let threshold = self.snap_threshold();
        let Some(TimelineDrag::Edge(drag)) = &mut self.tl.drag else {
            return;
        };
        let dx = f32::from(x - drag.start_x);
        if !drag.active && dx.abs() < DRAG_START_PX {
            return;
        }
        let mut asked = self.tl.scale.frames_for_dx(f64::from(dx));
        let mut snapped = None;
        if drag.kind.snaps() && self.tl.snapping != modifiers.alt {
            let (to, hit) = snap_to(drag.at(asked, rate), &self.tl.edit.targets, threshold);
            if hit {
                asked = drag.frames_to(to, rate);
                snapped = Some(to);
            }
        }
        let first = !drag.active;
        // Asked of the model with the drag set aside, as both belong to the workspace.
        let (kind, origin) = (drag.kind.clone(), drag.origin);
        let mut limits = std::mem::take(&mut drag.limits);
        let mut preview = std::mem::take(&mut self.tl.edit.preview);
        let with_linked = self.tl.edit.linked;
        let edit = |n| kind.edit(n, origin, rate, with_linked);
        let (frames, why) = limits.reach(
            asked,
            |n| match edit(n) {
                Some(e) => preview
                    .get(&self.project, self.file.generation(), self.seq, &e)
                    .as_ref()
                    .map(|_| ())
                    .map_err(Clone::clone),
                None => Ok(()),
            },
            |n, e| {
                edit(n)
                    .map(|edit| self.edit_error_text(&edit, &e, cx))
                    .unwrap_or_default()
            },
        );
        let why = why.map(str::to_string);
        self.tl.edit.preview = preview;
        let snapped = snapped.filter(|_| frames == asked);
        let mut moves = first;
        if let Some(TimelineDrag::Edge(drag)) = &mut self.tl.drag {
            drag.limits = limits;
            moves = drag.reached(asked, frames);
        }
        if first {
            self.timeline_transport.pause();
            self.share_work();
        }
        if moves {
            self.preview_edit(edit(frames).as_ref(), cx);
            self.show_dragged_edge();
        } else if self.tl.edit.limit != why || self.tl.edit.snapped != snapped {
            self.tl.edit.revision += 1;
            cx.notify();
        }
        (self.tl.edit.limit, self.tl.edit.snapped) = (why, snapped);
    }

    pub fn timeline_drag_end(&mut self, cx: &mut Context<Self>) {
        let edit = self.drag_edit();
        let Some(drag) = self.tl.drag.take() else {
            return;
        };
        self.release_drag(&drag);
        if let Some(edit) = edit {
            self.apply_edit(edit, cx);
        }
        match drag {
            TimelineDrag::Tool(drag) => self.drop_tool(drag, cx),
            TimelineDrag::Media(drag) => self.drop_media(drag, cx),
            _ => {}
        }
        self.restore_program();
        cx.notify();
    }

    /// The button was let go where the window heard nothing of it. An edit is made as it is
    /// shown; what was on its way to the timeline goes back, as nothing takes it out there.
    pub(crate) fn lost_drag(&mut self, cx: &mut Context<Self>) {
        if self.tl.drag.as_ref().is_some_and(TimelineDrag::is_held) {
            self.cancel_drag(cx);
        } else {
            self.timeline_drag_end(cx);
        }
    }

    /// Stops the drag in progress without applying it. Returns whether there was one.
    pub fn cancel_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.tl.drag.take() else {
            return false;
        };
        // The playhead stays where it was taken.
        self.release_drag(&drag);
        self.restore_program();
        cx.notify();
        true
    }

    /// Puts away what `drag` was using.
    fn release_drag(&mut self, drag: &TimelineDrag) {
        self.tl.autoscroll = None;
        self.tl.autoscroll_over = 0.0;
        if drag.edits() {
            self.tl.edit.end();
            self.end_trim_view();
        } else {
            self.end_scrub();
        }
        self.share_work();
    }

    /// The edit the drag would apply if it ended now; `None` when that changes nothing. A tool
    /// is dropped by [`Workspace::drop_tool`] and media by [`Workspace::drop_media`], which also
    /// show what they added.
    pub(super) fn drag_edit(&self) -> Option<Edit> {
        let with_linked = self.tl.edit.linked;
        match self.tl.drag.as_ref()? {
            TimelineDrag::Playhead | TimelineDrag::Tool(_) | TimelineDrag::Media(_) => None,
            TimelineDrag::Move { active: false, .. } => None,
            TimelineDrag::Move {
                delta,
                track,
                target,
                moving,
                block: Some(block),
                ..
            } => block.edit(self.sequence(), moving, *delta, *track, *target),
            &TimelineDrag::Move {
                clip,
                orig_start,
                delta,
                track,
                target,
                ..
            } => (delta != Time::ZERO || target != track).then(|| Edit::Move {
                clip,
                to: orig_start + delta,
                track: (target != track).then_some(target),
                with_linked,
            }),
            TimelineDrag::Edge(drag) => drag.edit(self.rate(), with_linked),
        }
    }

    /// Shows what `edit` would do, before it is done: the lanes draw its result (a moved clip
    /// aside, which is drawn over the project's), the transitions it would remove fade, and
    /// the status bar says why it can't be. `None`: the project as it is.
    pub(super) fn preview_edit(&mut self, edit: Option<&Edit>, cx: &mut Context<Self>) {
        self.refresh_lane_cache();
        let ui = &mut self.tl.edit;
        (ui.shown, ui.limit) = (None, None);
        ui.placed.clear();
        ui.removing.clear();
        ui.revision += 1;
        cx.notify();
        let Some(edit) = edit else { return };
        let generation = self.file.generation();
        let result = ui
            .preview
            .get(&self.project, generation, self.seq, edit)
            .clone();
        let moves = matches!(self.tl.drag, Some(TimelineDrag::Move { .. }));
        match result {
            Ok((seq, created)) => {
                self.tl.edit.removing = created.removed_transitions;
                if moves {
                    let (along, _) = self.moved_transitions();
                    self.tl.edit.removing.retain(|id| !along.contains_key(id));
                } else {
                    let base = self.sequence();
                    let mut tracks = self.tl.cache.preview(base, &seq);
                    // A new track is drawn on its strip: another row would move the ones there
                    // are.
                    tracks.retain(|t| base.track(t.id).is_some());
                    if matches!(self.tl.drag, Some(TimelineDrag::Media(_))) {
                        self.tl.edit.placed = created.clips;
                    }
                    self.tl.edit.shown = Some(Shown { seq, tracks });
                }
            }
            Err(e) => self.tl.edit.limit = Some(self.edit_error_text(edit, &e, cx)),
        }
    }

    /// The transitions that go along with the clips being moved, each with the track it lands
    /// on, and how much later all of them are.
    pub(super) fn moved_transitions(&self) -> (HashMap<TransitionId, TrackId>, Time) {
        let Some(TimelineDrag::Move {
            delta,
            track,
            target,
            moving,
            block: Some(block),
            active: true,
            ..
        }) = &self.tl.drag
        else {
            return (HashMap::new(), Time::ZERO);
        };
        let seq = self.sequence();
        let landing = landing(seq, *track, *target);
        let mut out = HashMap::new();
        for (on, tr) in block.kept(seq, moving, track != target) {
            let to = landing.get(&on).filter(|_| block.crosses(tr.from));
            out.insert(tr.id, to.copied().unwrap_or(on));
        }
        (out, *delta)
    }

    /// The sequence on screen: as the edit in progress would leave it, else the project's.
    pub(crate) fn shown_sequence(&self) -> &Sequence {
        let shown = self.tl.edit.shown.as_ref();
        shown.map_or(self.sequence(), |s| &s.seq)
    }

    /// Ends the preview of an edit made without a drag (a value field's).
    pub(crate) fn end_preview(&mut self, cx: &mut Context<Self>) {
        self.tl.edit.end();
        cx.notify();
    }

    /// Clips drawn away from their place because they are being moved.
    pub(super) fn drag_placements(&self) -> HashMap<ClipId, Placement> {
        let mut out = HashMap::new();
        if let Some(TimelineDrag::Move {
            clip,
            delta,
            track,
            target,
            moving,
            block,
            active: true,
            ..
        }) = &self.tl.drag
        {
            let landing = landing(self.sequence(), *track, *target);
            for id in moving {
                if let Some((on, c)) = self.tl.cache.place(*id) {
                    let crosses = id == clip || block.as_ref().is_some_and(|b| b.crosses(*id));
                    let to = landing.get(&on.id).filter(|_| crosses);
                    out.insert(
                        *id,
                        Placement {
                            track: to.copied().unwrap_or(on.id),
                            start: c.start + *delta,
                            duration: c.duration,
                        },
                    );
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::FrameRate;
    use fc_timeline::{Edge, TrackKind, TransitionSpec};

    /// The panels look whether to be drawn again when the pointer moves, not when what it does is
    /// worked out: the count is up by then.
    #[test]
    fn a_move_counts_at_once_and_is_worked_out_later() {
        let mut ui = EditUi::default();
        let was = ui.revision();
        ui.moved_on(Some(Time::ZERO));
        assert!(ui.stale && ui.revision() != was);
        assert_eq!(ui.snapped, Some(Time::ZERO));
        ui.end();
        assert!(!ui.stale, "nothing is worked out after the drag");
    }

    /// Frames are decoded while an edge is trimmed as while the playhead is dragged: other work
    /// makes room for both. An edge only held shows nothing yet, and the end of a transition
    /// and a moved clip never do.
    #[test]
    fn a_trim_shows_frames_once_it_moves() {
        let p = crate::demo::demo().project;
        let seq = p.sequence(0).unwrap();
        let v1 = seq.tracks_of(TrackKind::Video).next().unwrap();
        let clip = v1.clips()[0].id;
        let trim = |ripple| EdgeKind::Trim {
            clip,
            edge: Edge::Out,
            ripple,
        };
        let transition = EdgeKind::Transition {
            id: TransitionId(1),
            spec: TransitionSpec::cross_dissolve(FrameRate::FPS_24.time_of_frame(12)),
            end: Edge::Out,
        };
        let moved = |kind: EdgeKind| {
            let mut drag = EdgeDrag::new(trim(false), Pixels::ZERO, seq).unwrap();
            drag.kind = kind;
            assert!(!TimelineDrag::Edge(drag.clone()).shows_frames());
            drag.reached(3, 3);
            TimelineDrag::Edge(drag)
        };
        let roll = EdgeKind::Roll { clip };
        for kind in [trim(false), trim(true), roll, EdgeKind::Slip { clip }] {
            let drag = moved(kind);
            assert!(drag.shows_frames(), "{drag:?}");
        }
        assert!(!moved(transition).shows_frames());
        assert!(TimelineDrag::Playhead.shows_frames());
    }

    /// A clip taken on frame 100 is held by that frame, whatever is in view by now; a slip goes
    /// on from the frames it had.
    #[test]
    fn what_is_held_keeps_its_place_when_the_timeline_moves() {
        let mut was = TimeScale::new(FrameRate::FPS_24);
        was.px_per_frame = 2.0;
        let (start, at) = (px(200.), px(300.));
        let mut now = was;
        now.scroll_by_px(150.0);
        assert_eq!(retaken(start, at, false, &was, &now), px(50.));
        assert_eq!(retaken(start, at, true, &was, &now), start);
        // Zoomed in around the pointer, which is on frame 225 now.
        now.zoom_around(4.0, 300.0, 0.02);
        let frames = |start| now.frames_for_dx(f64::from(f32::from(at - start)));
        assert_eq!(frames(retaken(start, at, false, &was, &now)), 125);
        assert_eq!(frames(retaken(start, at, true, &was, &now)), 50);
    }
}
